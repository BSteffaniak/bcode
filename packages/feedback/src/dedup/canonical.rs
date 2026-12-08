//! Canonical fingerprints from agents' free-form hints and report text.

use bcode_feedback_models::{AgentReport, Fingerprint, FingerprintKind, MAX_FINGERPRINT_BYTES};

use super::entities;

/// Spellings agents use for each kind, after [`normalize_kind`].
const KIND_SYNONYMS: &[(&str, FingerprintKind)] = &[
    ("tool_unavailable", FingerprintKind::ToolUnavailable),
    ("unavailable_tool", FingerprintKind::ToolUnavailable),
    ("missing_tool", FingerprintKind::ToolUnavailable),
    ("tool_missing", FingerprintKind::ToolUnavailable),
    ("unknown_tool", FingerprintKind::ToolUnavailable),
    ("tool_not_found", FingerprintKind::ToolUnavailable),
    ("tool_not_available", FingerprintKind::ToolUnavailable),
    ("tool_not_offered", FingerprintKind::ToolUnavailable),
    ("no_such_tool", FingerprintKind::ToolUnavailable),
    ("tool_error", FingerprintKind::ToolError),
    ("tool_failure", FingerprintKind::ToolError),
    ("tool_failed", FingerprintKind::ToolError),
    ("tool_crash", FingerprintKind::ToolError),
    ("tool_crashed", FingerprintKind::ToolError),
    ("tool_panic", FingerprintKind::ToolError),
    ("tool_bug", FingerprintKind::ToolError),
    ("schema_rejected", FingerprintKind::SchemaRejected),
    ("schema", FingerprintKind::SchemaRejected),
    ("schema_error", FingerprintKind::SchemaRejected),
    ("schema_rejection", FingerprintKind::SchemaRejected),
    ("schema_mismatch", FingerprintKind::SchemaRejected),
    ("invalid_args", FingerprintKind::SchemaRejected),
    ("invalid_arguments", FingerprintKind::SchemaRejected),
    ("invalid_params", FingerprintKind::SchemaRejected),
    ("bad_args", FingerprintKind::SchemaRejected),
    ("args_rejected", FingerprintKind::SchemaRejected),
    ("arguments_rejected", FingerprintKind::SchemaRejected),
    ("plugin_load_failed", FingerprintKind::PluginLoadFailed),
    ("plugin_load_failure", FingerprintKind::PluginLoadFailed),
    ("plugin_load_error", FingerprintKind::PluginLoadFailed),
    ("plugin_failed_to_load", FingerprintKind::PluginLoadFailed),
    ("plugin_not_loaded", FingerprintKind::PluginLoadFailed),
    ("plugin_load", FingerprintKind::PluginLoadFailed),
    ("docs_mismatch", FingerprintKind::DocsMismatch),
    ("doc_mismatch", FingerprintKind::DocsMismatch),
    ("docs", FingerprintKind::DocsMismatch),
    ("doc", FingerprintKind::DocsMismatch),
    ("documentation", FingerprintKind::DocsMismatch),
    ("documentation_mismatch", FingerprintKind::DocsMismatch),
    ("stale_docs", FingerprintKind::DocsMismatch),
    ("docs_stale", FingerprintKind::DocsMismatch),
    ("docs_wrong", FingerprintKind::DocsMismatch),
    ("instructions_mismatch", FingerprintKind::DocsMismatch),
    ("output_truncated", FingerprintKind::OutputTruncated),
    ("truncated", FingerprintKind::OutputTruncated),
    ("truncated_output", FingerprintKind::OutputTruncated),
    ("truncation", FingerprintKind::OutputTruncated),
    ("output_truncation", FingerprintKind::OutputTruncated),
    ("permission_friction", FingerprintKind::PermissionFriction),
    ("permission", FingerprintKind::PermissionFriction),
    ("permissions", FingerprintKind::PermissionFriction),
    ("permission_prompt", FingerprintKind::PermissionFriction),
    ("permission_prompts", FingerprintKind::PermissionFriction),
    ("permission_denied", FingerprintKind::PermissionFriction),
    ("confusing_output", FingerprintKind::ConfusingOutput),
    ("confusing", FingerprintKind::ConfusingOutput),
    ("misleading", FingerprintKind::ConfusingOutput),
    ("misleading_output", FingerprintKind::ConfusingOutput),
    ("unclear_output", FingerprintKind::ConfusingOutput),
    ("workaround", FingerprintKind::Workaround),
    ("workarounds", FingerprintKind::Workaround),
    ("repeated_workaround", FingerprintKind::Workaround),
];

/// Most leading words of a hint read as the kind.
const MAX_KIND_WORDS: usize = 4;

/// Phrases that say a tool was not offered.
const UNAVAILABLE_PHRASES: &[&str] = &[
    "not offered",
    "wasn't offered",
    "isn't offered",
    "not in the tool list",
    "not in my tool list",
    "wasn't in the tool list",
    "isn't in the tool list",
    "wasn't in my tool list",
    "isn't in my tool list",
    "not in the list of tools",
    "not among the tools",
    "unknown tool",
    "no such tool",
    "tool not found",
    "not available",
    "isn't available",
    "wasn't available",
    "unavailable",
    "missing tool",
    "not exposed",
];

/// Leading words of a tool subject that are not the tool.
const TOOL_SUBJECT_FILLER: &[&str] = &["the", "a", "an", "tool", "tools", "missing", "call"];

/// Whether `word` spells a fingerprint kind.
pub(super) fn is_kind_word(word: &str) -> bool {
    kind_of(&normalize_kind(word)).is_some()
}

/// Map an agent's free-form fingerprint hint, and the report it came with, to a canonical
/// fingerprint. `None` when nothing maps into the vocabulary.
///
/// * A hint already in canonical form, such as a detector's `tool_error:shell.run:panic`, is
///   kept unchanged.
/// * Other hints are read as a kind, in any case and with `-`, `_` or spaces, or a synonym,
///   followed by `:`, `/`, `=` or a space and a subject. The subject is lowercased, limited to
///   `[a-z0-9._:/-]` and bounded; for tool and plugin kinds it is the bare name.
/// * A hint naming only a tool or plugin kind takes its subject from the report when the text
///   names exactly one tool or plugin. A hint naming only another kind maps to nothing, since
///   those kinds need a subject to mean one problem.
/// * Without a usable hint, a report whose text names exactly one tool together with words
///   saying it was not offered maps to `tool_unavailable`. No other kind is inferred.
#[must_use]
pub fn canonical_fingerprint(hint: Option<&str>, report: &AgentReport) -> Option<Fingerprint> {
    let hint = hint.map(str::trim).filter(|hint| !hint.is_empty());
    if let Some(hint) = hint {
        if let Ok(fingerprint) = hint.parse::<Fingerprint>() {
            return Some(fingerprint);
        }
        if let Some(fingerprint) = parse_hint(hint, report) {
            return Some(fingerprint);
        }
    }
    infer_tool_unavailable(report)
}

/// Read a non-canonical hint.
fn parse_hint(hint: &str, report: &AgentReport) -> Option<Fingerprint> {
    let lower = normalize_quotes(&hint.to_lowercase());
    let (kind, rest) = split_kind(&lower)?;
    let subject = match kind {
        FingerprintKind::ToolUnavailable
        | FingerprintKind::ToolError
        | FingerprintKind::SchemaRejected
        | FingerprintKind::PluginLoadFailed => name_subject(rest),
        _ => normalize_subject(rest),
    };
    let subject = subject.or_else(|| subject_from_report(kind, report))?;
    let max = MAX_FINGERPRINT_BYTES.saturating_sub(kind.as_str().len() + 1);
    let subject = bound(&subject, max)?;
    Fingerprint::new(kind, subject).ok()
}

/// The longest leading run of at most [`MAX_KIND_WORDS`] words that spells a kind, and the rest.
fn split_kind(lower: &str) -> Option<(FingerprintKind, &str)> {
    let mut found = None;
    let mut boundaries = lower
        .char_indices()
        .filter(|(_, c)| is_hint_separator(*c))
        .map(|(index, _)| index)
        .take(MAX_KIND_WORDS)
        .collect::<Vec<_>>();
    boundaries.push(lower.len());
    for end in boundaries {
        if let Some(kind) = kind_of(&normalize_kind(&lower[..end])) {
            found = Some((kind, end));
        }
    }
    let (kind, end) = found?;
    Some((kind, lower[end..].trim_start_matches(is_hint_separator)))
}

const fn is_hint_separator(c: char) -> bool {
    matches!(c, ':' | '/' | '=' | ' ' | '\t' | ',' | ';' | '|' | '>')
}

/// Lowercase, `[a-z0-9]` runs joined by single `_`.
fn normalize_kind(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_end_matches('_').to_owned()
}

fn kind_of(normalized: &str) -> Option<FingerprintKind> {
    KIND_SYNONYMS
        .iter()
        .find(|(name, _)| *name == normalized)
        .map(|(_, kind)| *kind)
}

/// Curly quotes as plain ones.
pub(super) fn normalize_quotes(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201c}' | '\u{201d}' => '"',
            other => other,
        })
        .collect()
}

/// The bare tool or plugin name at the start of `rest`.
fn name_subject(rest: &str) -> Option<String> {
    let cleaned: String = rest
        .chars()
        .map(|c| {
            if matches!(c, '`' | '"' | '\'') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let word = cleaned
        .split_whitespace()
        .find(|word| !TOOL_SUBJECT_FILLER.contains(word))?;
    let word = word.strip_prefix("functions.").unwrap_or(word);
    let word = word.trim_end_matches(['.', ',', ';', '!', '?', ')']);
    normalize_subject(word)
}

/// Lowercase, `[a-z0-9._:/-]` kept, other runs joined by `_`, trimmed.
fn normalize_subject(value: &str) -> Option<String> {
    let mut out = String::new();
    for c in value.chars().flat_map(char::to_lowercase) {
        if matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | ':' | '/' | '-') {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches(['_', ':']);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// `subject` cut to `max` bytes and trimmed again.
fn bound(subject: &str, max: usize) -> Option<String> {
    let cut = &subject[..subject.len().min(max)];
    let trimmed = cut.trim_end_matches(['_', ':']);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// A subject for a hint that named only its kind.
fn subject_from_report(kind: FingerprintKind, report: &AgentReport) -> Option<String> {
    match kind {
        FingerprintKind::ToolUnavailable
        | FingerprintKind::ToolError
        | FingerprintKind::SchemaRejected => {
            single(&entities::extract_entities(&report.item_text()).tools)
        }
        FingerprintKind::PluginLoadFailed => {
            single(&entities::extract_entities(&report.item_text()).plugins)
        }
        FingerprintKind::DocsMismatch
        | FingerprintKind::OutputTruncated
        | FingerprintKind::PermissionFriction
        | FingerprintKind::ConfusingOutput
        | FingerprintKind::Workaround => None,
    }
}

fn single(values: &std::collections::BTreeSet<String>) -> Option<String> {
    let mut iter = values.iter();
    match (iter.next(), iter.next()) {
        (Some(value), None) => Some(value.clone()),
        _ => None,
    }
}

/// `tool_unavailable:<tool>` when the report names exactly one tool and says it was not
/// offered.
fn infer_tool_unavailable(report: &AgentReport) -> Option<Fingerprint> {
    let text = report.item_text();
    let lower = normalize_quotes(&text.to_lowercase());
    if !UNAVAILABLE_PHRASES
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        return None;
    }
    let tool = single(&entities::extract_entities(&text).tools)?;
    let kind = FingerprintKind::ToolUnavailable;
    let subject = bound(
        &normalize_subject(&tool)?,
        MAX_FINGERPRINT_BYTES.saturating_sub(kind.as_str().len() + 1),
    )?;
    Fingerprint::new(kind, subject).ok()
}
