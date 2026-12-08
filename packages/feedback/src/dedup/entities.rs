//! Entities, error templates and text tokens extracted from report and item text.

use std::collections::BTreeSet;

use bcode_feedback_models::{Fingerprint, clip};

use super::canonical::{is_kind_word, normalize_quotes};
use super::{Entities, Features, MAX_CANDIDATE_TEXT_BYTES};

/// Most error templates kept per text.
const MAX_TEMPLATES: usize = 8;
/// Most bytes of one error template.
const MAX_TEMPLATE_BYTES: usize = 160;
/// Most entities kept per class.
const MAX_ENTITIES_PER_CLASS: usize = 16;
/// Words either side of a word searched for context such as "tool".
const CONTEXT_WINDOW: usize = 2;

/// Words that mark a neighbouring identifier as a tool.
const TOOL_WORDS: &[&str] = &["tool", "tools", "tool's"];
/// Words that mark a neighbouring identifier as a plugin.
const PLUGIN_WORDS: &[&str] = &["plugin", "plugins", "plugin's"];
/// Words that mark a neighbouring identifier as a configuration key.
const CONFIG_WORDS: &[&str] = &[
    "config",
    "configuration",
    "setting",
    "settings",
    "key",
    "option",
    "toml",
];
/// Words that mark a neighbouring identifier or number as an error code.
const ERROR_WORDS: &[&str] = &["error", "code", "errno", "reason", "kind"];
/// Words that mark a neighbouring three-digit number as an HTTP status.
const STATUS_WORDS: &[&str] = &["status", "http", "code"];
/// Applications whose plugin ids start with their name.
const PLUGIN_NAMESPACES: &[&str] = &["bcode", "bmux"];
/// Verbs that make `name.verb` or `name_verb` a tool name.
const TOOL_VERBS: &[&str] = &[
    "run", "read", "write", "list", "edit", "create", "update", "delete", "remove", "search",
    "note", "get", "set", "open", "close", "exec", "execute", "apply", "patch", "fetch", "grep",
    "glob", "find", "report", "query", "append", "rename", "move", "copy", "send", "spawn",
    "start", "stop", "kill", "show", "view", "diff", "commit", "replace", "insert", "upload",
    "download", "resolve", "attach", "detach", "answer", "triage", "submit", "call", "invoke",
    "lookup", "navigate", "click", "render", "preview", "publish", "load", "save", "status",
];
/// Prefixes and suffixes of snake-case error codes.
const CODE_PREFIXES: &[&str] = &["invalid_", "unknown_", "unsupported_", "rate_limit"];
const CODE_SUFFIXES: &[&str] = &[
    "_error",
    "_failed",
    "_denied",
    "_exceeded",
    "_not_found",
    "_timeout",
    "_invalid",
    "_request",
    "_unavailable",
    "_forbidden",
    "_unauthorized",
];
/// POSIX error names kept as codes.
const ERRNO_NAMES: &[&str] = &[
    "ENOENT",
    "EACCES",
    "EPERM",
    "EEXIST",
    "ETIMEDOUT",
    "ECONNREFUSED",
    "ECONNRESET",
    "EPIPE",
    "ENOSPC",
    "EAGAIN",
];
/// File extensions that make `name.ext` a path.
const FILE_EXTENSIONS: &[&str] = &[
    "rs", "toml", "md", "json", "jsonl", "yaml", "yml", "ts", "tsx", "js", "jsx", "py", "sh",
    "txt", "lock", "html", "css", "sql", "log", "nu", "zsh", "db", "csv", "c", "h", "go",
];
/// Names shaped like files that are well-known sites.
const NOT_PATHS: &[&str] = &["docs.rs"];
/// Directory names that start a path inside a repository.
const REPO_ROOT_DIRS: &[&str] = &["packages", "plugins", "crates", "xtask", ".github"];
const REPO_SOURCE_DIRS: &[&str] = &["src", "docs", "scripts", "tests", "examples", "benches"];
/// Fragments that make a sentence an error message.
const ERROR_MARKERS: &[&str] = &[
    "error:",
    "error[",
    "failed",
    "failure",
    "panicked at",
    "panic",
    "exception",
    "timed out",
    "denied",
    "not found",
    "no such",
    "fatal",
    "cannot ",
    "could not",
    "unable to",
    "invalid",
    "rejected",
];
/// Labels the item text puts before each report field.
const FIELD_LABELS: &[&str] = &["what happened:", "expected:", "impact:", "evidence:"];
/// Words too common to tell problems apart.
const STOPWORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "also", "am", "an", "and", "any", "are", "as", "at",
    "be", "because", "been", "before", "being", "but", "by", "can", "could", "did", "do", "does",
    "doing", "during", "each", "else", "evidence", "expect", "expected", "few", "for", "from",
    "had", "happen", "happened", "has", "have", "he", "her", "here", "his", "how", "i", "if",
    "impact", "in", "into", "is", "it", "its", "just", "me", "more", "most", "my", "no", "nor",
    "not", "of", "on", "only", "or", "other", "our", "out", "over", "own", "same", "she", "should",
    "so", "some", "such", "than", "that", "the", "their", "them", "then", "there", "these", "they",
    "this", "those", "to", "too", "under", "until", "up", "very", "was", "we", "were", "what",
    "when", "which", "while", "who", "why", "will", "with", "would", "you", "your",
];

/// Lowercase, `[a-z0-9]` runs joined by single `_`, with a plural `s` dropped, so `Tools`,
/// `tool` and ` TOOLS ` agree.
#[must_use]
pub fn normalize_area(area: &str) -> String {
    let mut out = String::new();
    for c in area.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    let out = out.trim_end_matches('_');
    match out.strip_suffix('s') {
        Some(stem) if stem.len() >= 3 && !stem.ends_with('s') => stem.to_owned(),
        _ => out.to_owned(),
    }
}

/// Features of `text`.
pub(super) fn features(
    app: &str,
    area: Option<&str>,
    fingerprint: Option<Fingerprint>,
    text: &str,
) -> Features {
    let text = normalize_quotes(&clip(text, MAX_CANDIDATE_TEXT_BYTES));
    Features {
        app: app.trim().to_owned(),
        area: area.map(normalize_area).filter(|area| !area.is_empty()),
        fingerprint,
        entities: extract_entities(&text),
        templates: templates(&text),
        tokens: tokens(&text),
    }
}

/// One whitespace-separated word of the text.
struct Word<'a> {
    /// The word without surrounding punctuation and quotes.
    core: &'a str,
    /// `core` lowercased.
    lower: String,
    /// Whether it was backticked or quoted.
    quoted: bool,
    /// Whether it was a bracketed `[section]`.
    section: bool,
}

fn words(text: &str) -> Vec<Word<'_>> {
    text.split_whitespace()
        .filter_map(|raw| {
            let unpunctuated = raw.trim_end_matches([',', ';', '.', ':', '!', '?']);
            let section = unpunctuated.len() > 2
                && unpunctuated.starts_with('[')
                && unpunctuated.ends_with(']');
            let quoted = raw.starts_with(['`', '"', '\'']);
            let core = raw
                .trim_start_matches(['`', '"', '\'', '(', '[', '{', '<'])
                .trim_end_matches([
                    '`', '"', '\'', ')', ']', '}', '>', ',', ';', '.', ':', '!', '?',
                ]);
            (!core.is_empty()).then(|| Word {
                core,
                lower: core.to_lowercase(),
                quoted,
                section,
            })
        })
        .collect()
}

/// Whether a word within [`CONTEXT_WINDOW`] of `index` is in `set`.
fn near(words: &[Word<'_>], index: usize, set: &[&str]) -> bool {
    let start = index.saturating_sub(CONTEXT_WINDOW);
    let end = (index + CONTEXT_WINDOW + 1).min(words.len());
    (start..end)
        .filter(|other| *other != index)
        .any(|other| set.contains(&words[other].lower.as_str()))
}

/// Entities named in `text`.
pub(super) fn extract_entities(text: &str) -> Entities {
    let text = normalize_quotes(text);
    let words = words(&text);
    let mut entities = Entities::default();
    for (index, word) in words.iter().enumerate() {
        classify(&words, index, word, &mut entities);
    }
    entities
}

fn insert(set: &mut BTreeSet<String>, value: String) {
    if set.len() < MAX_ENTITIES_PER_CLASS {
        set.insert(value);
    }
}

fn classify(words: &[Word<'_>], index: usize, word: &Word<'_>, entities: &mut Entities) {
    if word.section {
        if let Some(key) = identifier(&word.lower) {
            insert(&mut entities.config_keys, key.to_owned());
        }
        return;
    }
    if let Some(path) = normalize_path(word.core) {
        insert(&mut entities.paths, path);
        return;
    }
    if let Some(code) = error_code(words, index, word) {
        insert(&mut entities.error_codes, code);
        return;
    }
    let Some(name) = identifier(&word.lower) else {
        return;
    };
    if is_kind_word(name) {
        return;
    }
    let dotted = name.contains('.');
    let snake = name.contains('_');
    let verb_shaped = verb_shaped(name);
    let tool_context = near(words, index, TOOL_WORDS);
    if dotted {
        let parts: Vec<&str> = name.split('.').collect();
        if parts.iter().any(|part| part.len() < 2) {
            return;
        }
        let last_is_verb = parts.last().is_some_and(|part| TOOL_VERBS.contains(part));
        if parts.len() == 2 && PLUGIN_NAMESPACES.contains(&parts[0]) {
            insert(&mut entities.plugins, name.to_owned());
        } else if (parts[0].contains('_') && !last_is_verb)
            || (near(words, index, CONFIG_WORDS) && !tool_context)
        {
            insert(&mut entities.config_keys, name.to_owned());
        } else if near(words, index, PLUGIN_WORDS) && !tool_context {
            insert(&mut entities.plugins, name.to_owned());
        } else if tool_context || (parts.len() == 2 && last_is_verb) {
            insert(&mut entities.tools, name.to_owned());
        } else if snake {
            insert(&mut entities.config_keys, name.to_owned());
        } else if word.quoted && parts.len() == 2 {
            insert(&mut entities.tools, name.to_owned());
        }
    } else if snake {
        if near(words, index, CONFIG_WORDS) && !tool_context {
            insert(&mut entities.config_keys, name.to_owned());
        } else if word.quoted && near(words, index, PLUGIN_WORDS) && !tool_context {
            insert(&mut entities.plugins, name.to_owned());
        } else if tool_context || word.quoted || verb_shaped {
            insert(&mut entities.tools, name.to_owned());
        }
    } else if word.quoted && tool_context && !STOPWORDS.contains(&name) && name.len() >= 2 {
        insert(&mut entities.tools, name.to_owned());
    }
}

/// Whether a later `.` or `_` segment of `name` is a tool verb, as in `page_create`.
fn verb_shaped(name: &str) -> bool {
    let segments: Vec<&str> = name.split(['.', '_']).collect();
    segments.len() >= 2
        && segments
            .iter()
            .skip(1)
            .any(|segment| TOOL_VERBS.contains(segment))
}

/// `value` when it is a lowercase identifier: a letter, then letters, digits, `_`, `.` or
/// `-`, at most 64 bytes, with no empty `.` segment.
fn identifier(value: &str) -> Option<&str> {
    let first = value.chars().next()?;
    (first.is_ascii_lowercase()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-'))
        && !value.ends_with(['.', '_', '-'])
        && !value.contains(".."))
    .then_some(value)
}

fn error_code(words: &[Word<'_>], index: usize, word: &Word<'_>) -> Option<String> {
    let core = word.core;
    let bytes = core.as_bytes();
    if bytes.len() == 5 && bytes[0] == b'E' && bytes[1..].iter().all(u8::is_ascii_digit) {
        return Some(core.to_owned());
    }
    if ERRNO_NAMES.contains(&core) {
        return Some(core.to_owned());
    }
    if bytes.len() == 3
        && bytes.iter().all(u8::is_ascii_digit)
        && (b'1'..=b'5').contains(&bytes[0])
        && near(words, index, STATUS_WORDS)
    {
        return Some(format!("http_{core}"));
    }
    let lower = identifier(&word.lower)?;
    if lower.contains('_')
        && !lower.contains('.')
        && !near(words, index, TOOL_WORDS)
        && !is_kind_word(lower)
        && (CODE_PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
            || CODE_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
            || (near(words, index, ERROR_WORDS) && !word.quoted && !verb_shaped(lower)))
    {
        return Some(lower.to_owned());
    }
    None
}

/// A normalized path when `value` looks like one: home directories, repository checkout
/// prefixes and a leading `./` stripped, a `:line:col` suffix dropped, and only the extension
/// lowercased.
pub(super) fn normalize_path(value: &str) -> Option<String> {
    if value.contains("://")
        || value.chars().any(char::is_whitespace)
        || NOT_PATHS.contains(&value.to_ascii_lowercase().as_str())
    {
        return None;
    }
    let mut path = value;
    for _ in 0..2 {
        if let Some((head, tail)) = path.rsplit_once(':')
            && !tail.is_empty()
            && tail.bytes().all(|byte| byte.is_ascii_digit())
        {
            path = head;
        }
    }
    let path = path.trim_end_matches(['.', ',', ':']);
    if !path.chars().any(char::is_alphanumeric) || path.contains(':') {
        return None;
    }
    let file = path.rsplit('/').next().unwrap_or(path);
    let extension = file
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty() || file.starts_with('.'))
        .map(|(_, extension)| extension)
        .filter(|extension| FILE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()));
    let absolute = path.starts_with('/') || path.starts_with("~/");
    let looks_like_path = if path.contains('/') {
        absolute
            || path.starts_with("./")
            || path.starts_with("../")
            || extension.is_some()
            || path.matches('/').count() >= 2
    } else {
        extension.is_some()
            && file
                .split('.')
                .next()
                .is_some_and(|stem| !PLUGIN_NAMESPACES.contains(&stem))
    };
    if !looks_like_path {
        return None;
    }
    let mut relative = strip_home(path);
    while let Some(rest) = relative.strip_prefix("./") {
        relative = rest;
    }
    let relative = if absolute {
        strip_checkout(relative)
    } else {
        relative
    };
    let relative = relative.trim_start_matches('/');
    if relative.is_empty() {
        return None;
    }
    Some(extension.map_or_else(
        || relative.to_owned(),
        |extension| {
            format!(
                "{}{}",
                &relative[..relative.len() - extension.len()],
                extension.to_ascii_lowercase()
            )
        },
    ))
}

/// `path` without `~/`, `/home/<user>/`, `/Users/<user>/` or `/root/`.
fn strip_home(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix("~/") {
        return rest;
    }
    if let Some(rest) = path.strip_prefix("/root/") {
        return rest;
    }
    for home in ["/home/", "/Users/"] {
        if let Some(rest) = path.strip_prefix(home) {
            return rest.split_once('/').map_or(rest, |(_, rest)| rest);
        }
    }
    path
}

/// `path` from its first repository directory on, such as `packages/...`, so checkouts and
/// worktrees in different places agree.
fn strip_checkout(path: &str) -> &str {
    for roots in [REPO_ROOT_DIRS, REPO_SOURCE_DIRS] {
        let mut offset = 0;
        for segment in path.split('/') {
            if roots.contains(&segment) && offset + segment.len() < path.len() {
                return &path[offset..];
            }
            offset += segment.len() + 1;
        }
    }
    path
}

/// Error templates of `text`: sentences that read as errors, with variable parts replaced by
/// placeholders.
pub(super) fn templates(text: &str) -> BTreeSet<String> {
    let mut templates = BTreeSet::new();
    for line in text.lines() {
        let mut line = line.trim();
        let lower = line.to_lowercase();
        if let Some(label) = FIELD_LABELS.iter().find(|label| lower.starts_with(**label)) {
            line = line[label.len()..].trim_start();
        }
        for sentence in line.split(". ") {
            if templates.len() >= MAX_TEMPLATES {
                return templates;
            }
            let lower = sentence.to_lowercase();
            if !ERROR_MARKERS.iter().any(|marker| lower.contains(marker)) {
                continue;
            }
            let start = ["error:", "error["]
                .iter()
                .filter_map(|marker| lower.find(marker))
                .min()
                .filter(|start| sentence.is_char_boundary(*start))
                .unwrap_or(0);
            if let Some(template) = templatize(&sentence[start..]) {
                templates.insert(template);
            }
        }
    }
    templates
}

/// `sentence` with quoted strings, paths, ids, timestamps and numbers replaced, lowercased and
/// with whitespace collapsed; `None` when too little fixed text remains to identify an error.
pub(super) fn templatize(sentence: &str) -> Option<String> {
    let unquoted = replace_quoted(&normalize_quotes(sentence));
    let mut words = Vec::new();
    for raw in unquoted.split_whitespace() {
        let start = raw
            .find(|c: char| !matches!(c, '(' | '[' | '{' | '<'))
            .unwrap_or(raw.len());
        let end = raw
            .rfind(|c: char| !matches!(c, ')' | ']' | '}' | '>' | ',' | ';' | '.' | ':' | '!'))
            .map_or(start, |index| index + 1)
            .max(start);
        let (prefix, core, suffix) = (&raw[..start], &raw[start..end], &raw[end..]);
        let replaced = if core == "<str>" {
            core.to_owned()
        } else if normalize_path(core).is_some() && core.contains('/') {
            "<path>".to_owned()
        } else if is_id(core) {
            "<id>".to_owned()
        } else if is_timestamp(core) {
            "<ts>".to_owned()
        } else {
            replace_numbers(&core.to_lowercase())
        };
        words.push(format!("{prefix}{replaced}{suffix}").to_lowercase());
    }
    let template = clip(&words.join(" "), MAX_TEMPLATE_BYTES);
    let fixed_words = template
        .split(|c: char| !c.is_ascii_alphabetic() && c != '<' && c != '>')
        .filter(|word| word.len() >= 3 && !word.starts_with('<'))
        .count();
    (fixed_words >= 2 && template.len() >= 12).then_some(template)
}

/// Backticked, double-quoted and single-quoted spans replaced by `<str>`. A single quote
/// opens a span only after a non-alphanumeric character, so contractions stay.
fn replace_quoted(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        let opens = matches!(c, '`' | '"')
            || (c == '\''
                && (index == 0 || !chars[index - 1].is_alphanumeric())
                && chars
                    .get(index + 1)
                    .is_some_and(|next| !next.is_whitespace()));
        if opens
            && let Some(close) = (index + 1..chars.len()).find(|other| {
                chars[*other] == c
                    && (c != '\''
                        || chars
                            .get(other + 1)
                            .is_none_or(|next| !next.is_alphanumeric()))
            })
        {
            out.push_str("<str>");
            index = close + 1;
            continue;
        }
        out.push(c);
        index += 1;
    }
    out
}

/// UUIDs and hexadecimal ids or hashes of at least 7 digits.
fn is_id(value: &str) -> bool {
    let hex = value.strip_prefix("0x").unwrap_or(value);
    let uuid = value.len() == 36
        && value.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && value
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_hexdigit());
    let hash = hex.len() >= 7
        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        && hex.bytes().any(|byte| byte.is_ascii_digit())
        && (hex.bytes().any(|byte| byte.is_ascii_alphabetic()) || value.starts_with("0x"));
    uuid || hash
}

/// Dates such as `2026-12-08`, `2026-12-08T10:00:00Z`, and times such as `10:00:00`.
fn is_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    let date = bytes.len() >= 10
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[7] == b'-';
    let time = bytes.len() >= 8
        && bytes[..2].iter().all(u8::is_ascii_digit)
        && bytes[2] == b':'
        && bytes[5] == b':';
    date || time
}

/// Runs of digits, with inner `.`, replaced by `<n>`.
fn replace_numbers(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            while chars
                .peek()
                .is_some_and(|next| next.is_ascii_digit() || *next == '.')
            {
                chars.next();
            }
            out.push_str("<n>");
        } else {
            out.push(c);
        }
    }
    out
}

/// Normalized text tokens of `text` for similarity.
///
/// Tokens are lowercase runs of letters, digits, `_` and `.`, with outer `.` and `_` trimmed,
/// so identifiers such as `shell.run` stay whole. Stopwords, numbers and one-character tokens
/// are dropped; plain words lose a plural or `-ed`/`-ing` ending.
pub(super) fn tokens(text: &str) -> Vec<String> {
    let text = clip(text, MAX_CANDIDATE_TEXT_BYTES).to_lowercase();
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .map(|token| token.trim_matches(['.', '_']))
        .filter(|token| token.chars().count() >= 2)
        .filter(|token| {
            !token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
        })
        .filter(|token| !STOPWORDS.contains(token))
        .map(stem)
        .filter(|token| !STOPWORDS.contains(&token.as_str()))
        .collect()
}

/// A plain word without a plural, `-ed` or `-ing` ending; identifiers are kept whole.
fn stem(token: &str) -> String {
    if token.contains(['_', '.']) || token.bytes().any(|byte| byte.is_ascii_digit()) {
        return token.to_owned();
    }
    let len = token.len();
    if len > 5
        && let Some(stem) = token.strip_suffix("ing")
    {
        return stem.to_owned();
    }
    if len > 4
        && let Some(stem) = token.strip_suffix("ied")
    {
        return format!("{stem}y");
    }
    if len > 4
        && let Some(stem) = token.strip_suffix("ies")
    {
        return format!("{stem}y");
    }
    if len > 4
        && let Some(stem) = token.strip_suffix("ed")
    {
        return stem.to_owned();
    }
    if len > 3
        && !token.ends_with("ss")
        && !token.ends_with("us")
        && !token.ends_with("is")
        && let Some(stem) = token.strip_suffix('s')
    {
        return stem.to_owned();
    }
    token.to_owned()
}
