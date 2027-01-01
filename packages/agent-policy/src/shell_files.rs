//! Safe resolution of statically known sourced files (`source`/`.)`, shell `< file` stdin
//! scripts, and known-folder redirections during policy evaluation.

use crate::places::Places;
use crate::{Action, action_precedence};
use bcode_shell_command_analysis::{
    DynamicTargetInfo, FolderBase, KnownRedirectionFolder, StaticShellFile,
};
use bcode_shell_command_analysis_models::{
    ShellAnalysis, ShellAnalysisCompleteness, ShellAnalysisRequest, ShellIncompleteReason,
    ShellSourceSpan,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

/// Maximum nesting depth when a sourced file itself sources another static file.
const MAX_SOURCE_DEPTH: usize = 4;

/// Maximum bytes read from a single sourced or stdin-redirected shell file.
const MAX_SHELL_FILE_BYTES: u64 = 64 * 1024;

/// Maximum total sourced/stdin files resolved for one shell command.
const MAX_SHELL_FILES: usize = 8;

/// Outcome of resolving static `source`/`.` files and shell `< file` scripts.
pub enum ResolvedShellFiles {
    /// No static shell files applied; evaluate the original analysis unchanged.
    Unchanged,
    /// A `read` rule explicitly denied or asked about a sourced/stdin file.
    ReadRestricted {
        action: Action,
        path: String,
        pattern: String,
    },
    /// One or more static shell files could not be read or contained uncheckable syntax.
    Unverifiable(String),
    /// All static shell files were safely read and analyzed.
    Resolved {
        /// Re-analyzed combined program with `sourced` files inlined (and `sh < file` analyses
        /// attached in `extra_analyses`).
        combined: ShellAnalysis,
        /// Fresh dynamic target info for `combined`.
        combined_targets: DynamicTargetInfo,
        /// Standalone analyses for non-sourced (`sh < file`) stdin scripts.
        extra_analyses: Vec<(ShellAnalysis, DynamicTargetInfo)>,
        /// Spans of `DynamicShellSource` reasons in `combined` that were resolved by
        /// `extra_analyses` (so they do not leave `combined` incomplete).
        resolved_stdin_spans: BTreeSet<(u32, u32)>,
        /// Original `source`/`.` commands that were inlined, retained so command rules such as
        /// `"source *" = "deny"` still evaluate them.
        inlined_source_commands: Vec<bcode_shell_command_analysis_models::ShellCommand>,
    },
}

/// Resolve static `source`/`.` files and shell `< file` / positional / `--rcfile` scripts
/// referenced by `analysis`.
pub fn resolve_shell_files(
    analysis: &ShellAnalysis,
    targets: &DynamicTargetInfo,
    read_rules: &BTreeMap<String, Action>,
    cwd: &Path,
    authorized_worktree: Option<&Path>,
) -> ResolvedShellFiles {
    if targets.static_shell_files.is_empty() {
        return ResolvedShellFiles::Unchanged;
    }
    let ShellAnalysisCompleteness::Incomplete { reasons } = &analysis.completeness else {
        return ResolvedShellFiles::Unchanged;
    };
    let dynamic_spans: BTreeSet<(u32, u32)> = reasons
        .iter()
        .filter_map(|reason| match reason {
            ShellIncompleteReason::DynamicShellSource { span } => Some((span.start, span.end)),
            _ => None,
        })
        .collect();
    if dynamic_spans.is_empty() {
        return ResolvedShellFiles::Unchanged;
    }

    let mut visited = BTreeSet::new();
    let mut files_used = 0_usize;
    let mut sourced_replacements: Vec<(ShellSourceSpan, String)> = Vec::new();
    let mut inlined_source_commands = Vec::new();
    let mut extra_analyses = Vec::new();
    let mut resolved_stdin_spans = BTreeSet::new();

    for file in &targets.static_shell_files {
        if !dynamic_spans.contains(&(file.span.start, file.span.end)) {
            continue;
        }
        let Some(path_str) = resolve_static_file_path(file, cwd) else {
            continue;
        };
        let (file_analysis, file_targets) = match load_and_analyze_shell_file(
            &path_str,
            file.posix && !file.sourced,
            read_rules,
            cwd,
            authorized_worktree,
            &mut visited,
            &mut files_used,
            &mut inlined_source_commands,
        ) {
            Ok(pair) => pair,
            Err(FileCheckError::ReadRestricted {
                action,
                path,
                pattern,
            }) => {
                return ResolvedShellFiles::ReadRestricted {
                    action,
                    path,
                    pattern,
                };
            }
            Err(FileCheckError::Unverifiable(reason)) => {
                return ResolvedShellFiles::Unverifiable(reason);
            }
        };

        if file.sourced {
            // Retain the original `source`/`.` command so command rules (e.g. `"source *" = "deny"`)
            // still evaluate it.
            if let Some(orig) = analysis
                .commands
                .iter()
                .find(|cmd| cmd.span == file.command_span)
            {
                inlined_source_commands.push(orig.clone());
            }
            let inlined = if file_analysis.source.trim().is_empty() {
                "{ :; }".to_owned()
            } else {
                format!("{{\n{}\n}}", file_analysis.source)
            };
            sourced_replacements.push((file.command_span, inlined));
        } else {
            resolved_stdin_spans.insert((file.span.start, file.span.end));
            extra_analyses.push((file_analysis, file_targets));
        }
    }

    if sourced_replacements.is_empty() && extra_analyses.is_empty() {
        return ResolvedShellFiles::Unchanged;
    }
    if sourced_replacements.is_empty() {
        return ResolvedShellFiles::Resolved {
            combined: analysis.clone(),
            combined_targets: targets.clone(),
            extra_analyses,
            resolved_stdin_spans,
            inlined_source_commands,
        };
    }
    inline_sourced_files(
        &analysis.source,
        sourced_replacements,
        extra_analyses,
        inlined_source_commands,
    )
}

#[allow(clippy::too_many_arguments)]
fn load_and_analyze_shell_file(
    path_str: &str,
    posix: bool,
    read_rules: &BTreeMap<String, Action>,
    cwd: &Path,
    authorized_worktree: Option<&Path>,
    visited: &mut BTreeSet<PathBuf>,
    files_used: &mut usize,
    inlined_source_commands: &mut Vec<bcode_shell_command_analysis_models::ShellCommand>,
) -> Result<(ShellAnalysis, DynamicTargetInfo), FileCheckError> {
    if *files_used >= MAX_SHELL_FILES {
        return Err(FileCheckError::Unverifiable(format!(
            "more than {MAX_SHELL_FILES} sourced or redirected shell files cannot be checked \
             in one command; split into separate commands"
        )));
    }
    if let Some((action, pattern)) =
        check_read_rules(read_rules, cwd, authorized_worktree, path_str)
    {
        return Err(FileCheckError::ReadRestricted {
            action,
            path: path_str.to_owned(),
            pattern,
        });
    }
    let contents =
        read_regular_shell_file(path_str, cwd, visited).map_err(FileCheckError::Unverifiable)?;
    *files_used += 1;

    analyze_shell_file(
        &contents,
        posix,
        read_rules,
        cwd,
        authorized_worktree,
        visited,
        files_used,
        inlined_source_commands,
        1,
    )
    .map_err(|err| match err {
        FileCheckError::ReadRestricted { .. } => err,
        FileCheckError::Unverifiable(reason) => {
            FileCheckError::Unverifiable(format!("in {path_str}: {reason}"))
        }
    })
}

fn inline_sourced_files(
    source: &str,
    mut sourced_replacements: Vec<(ShellSourceSpan, String)>,
    extra_analyses: Vec<(ShellAnalysis, DynamicTargetInfo)>,
    inlined_source_commands: Vec<bcode_shell_command_analysis_models::ShellCommand>,
) -> ResolvedShellFiles {
    // Inline sourced files from highest offset to lowest so earlier spans stay valid.
    sourced_replacements.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    let mut combined_source = source.to_owned();
    let mut prev_start = usize::MAX;
    for (span, replacement) in sourced_replacements {
        let start = span.start as usize;
        let end = span.end as usize;
        if end > prev_start || end > combined_source.len() || start > end {
            return ResolvedShellFiles::Unverifiable(
                "overlapping sourced file spans could not be checked; run each sourced file in \
                 a separate command"
                    .to_owned(),
            );
        }
        prev_start = start;
        combined_source.replace_range(start..end, &replacement);
    }

    let request = ShellAnalysisRequest::posix(combined_source);
    let combined = match bcode_shell_command_analysis::analyze(&request) {
        Ok(combined) => combined,
        Err(error) => {
            return ResolvedShellFiles::Unverifiable(format!(
                "sourced file could not be analyzed with the following commands: {}; write the \
                 commands directly",
                error.message
            ));
        }
    };
    let combined_targets =
        bcode_shell_command_analysis::inspect_dynamic_targets(&request).unwrap_or_default();

    ResolvedShellFiles::Resolved {
        combined,
        combined_targets,
        extra_analyses,
        // Pre-inline stdin spans shifted when sourced files were inlined; leave empty so any
        // remaining stdin file in the combined command stays conservative.
        resolved_stdin_spans: BTreeSet::new(),
        inlined_source_commands,
    }
}

enum FileCheckError {
    ReadRestricted {
        action: Action,
        path: String,
        pattern: String,
    },
    Unverifiable(String),
}

#[allow(clippy::too_many_arguments)]
fn analyze_shell_file(
    contents: &str,
    posix_sh: bool,
    read_rules: &BTreeMap<String, Action>,
    cwd: &Path,
    authorized_worktree: Option<&Path>,
    visited: &mut BTreeSet<PathBuf>,
    files_used: &mut usize,
    inlined_source_commands: &mut Vec<bcode_shell_command_analysis_models::ShellCommand>,
    depth: usize,
) -> Result<(ShellAnalysis, DynamicTargetInfo), FileCheckError> {
    let request = ShellAnalysisRequest::posix(contents);
    let (analysis, targets) = if posix_sh {
        bcode_shell_command_analysis::analyze_sh(&request)
            .map_err(|error| FileCheckError::Unverifiable(error.message))?
    } else {
        let analysis = bcode_shell_command_analysis::analyze(&request)
            .map_err(|error| FileCheckError::Unverifiable(error.message))?;
        let targets = bcode_shell_command_analysis::inspect_dynamic_targets(&request)
            .map_err(|error| FileCheckError::Unverifiable(error.message))?;
        (analysis, targets)
    };
    if analysis.completeness.is_complete() {
        return Ok((analysis, targets));
    }
    if depth < MAX_SOURCE_DEPTH && !targets.static_shell_files.is_empty() {
        // Check if nested sourced files explain the gap.
        let ShellAnalysisCompleteness::Incomplete { reasons } = &analysis.completeness else {
            return Ok((analysis, targets));
        };
        let all_dynamic_source = reasons
            .iter()
            .all(|reason| matches!(reason, ShellIncompleteReason::DynamicShellSource { .. }));
        if all_dynamic_source {
            let mut replacements = Vec::new();
            for nested in &targets.static_shell_files {
                if !nested.sourced || *files_used >= MAX_SHELL_FILES {
                    break;
                }
                let Some(path_str) = resolve_static_file_path(nested, cwd) else {
                    continue;
                };
                if let Some((action, pattern)) =
                    check_read_rules(read_rules, cwd, authorized_worktree, &path_str)
                {
                    return Err(FileCheckError::ReadRestricted {
                        action,
                        path: path_str,
                        pattern,
                    });
                }
                let nested_contents = read_regular_shell_file(&path_str, cwd, visited)
                    .map_err(FileCheckError::Unverifiable)?;
                *files_used += 1;
                let (nested_analysis, _) = analyze_shell_file(
                    &nested_contents,
                    posix_sh,
                    read_rules,
                    cwd,
                    authorized_worktree,
                    visited,
                    files_used,
                    inlined_source_commands,
                    depth + 1,
                )?;
                if let Some(orig) = analysis
                    .commands
                    .iter()
                    .find(|cmd| cmd.span == nested.command_span)
                {
                    inlined_source_commands.push(orig.clone());
                }
                let inlined = if nested_analysis.source.trim().is_empty() {
                    "{ :; }".to_owned()
                } else {
                    format!("{{\n{}\n}}", nested_analysis.source)
                };
                replacements.push((nested.command_span, inlined));
            }
            if !replacements.is_empty() {
                replacements.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
                let mut combined = analysis.source.clone();
                for (span, text) in replacements {
                    if (span.end as usize) <= combined.len() && span.start <= span.end {
                        combined.replace_range(span.start as usize..span.end as usize, &text);
                    }
                }
                let req = ShellAnalysisRequest::posix(combined);
                let next_analysis = bcode_shell_command_analysis::analyze(&req)
                    .map_err(|error| FileCheckError::Unverifiable(error.message))?;
                let next_targets = bcode_shell_command_analysis::inspect_dynamic_targets(&req)
                    .map_err(|error| FileCheckError::Unverifiable(error.message))?;
                if next_analysis.completeness.is_complete() {
                    return Ok((next_analysis, next_targets));
                }
            }
        }
    }
    let gap = crate::refusal::analysis_gap(&analysis)
        .unwrap_or_else(|| "the file uses shell syntax that cannot be checked".to_owned());
    Err(FileCheckError::Unverifiable(gap))
}

/// Join a non-empty relative suffix onto `base`, collapsing leading `/` so `Path::join` can
/// never discard `base` (matching POSIX shell path semantics for `$PWD//foo` and `$HOME//foo`).
fn join_relative(base: &Path, relative: &str) -> Option<PathBuf> {
    let trimmed = relative.trim_start_matches('/');
    if trimmed.is_empty() || Path::new(trimmed).is_absolute() {
        return None;
    }
    Some(base.join(trimmed))
}

fn resolve_static_file_path(file: &StaticShellFile, cwd: &Path) -> Option<String> {
    match &file.base {
        FolderBase::Literal(_) => {
            // In Bash, `source foo` without a `/` searches `$PATH` before `cwd`, which depends on
            // the runtime `$PATH`. Only paths containing `/` are certain.
            if file.sourced && !file.path.contains('/') {
                return None;
            }
            Some(file.path.clone())
        }
        FolderBase::Home => {
            let home = abs_env_dir("HOME")?;
            Some(
                join_relative(&home, &file.path)?
                    .to_string_lossy()
                    .into_owned(),
            )
        }
        FolderBase::Pwd => {
            if !cwd.is_absolute() {
                return None;
            }
            Some(
                join_relative(cwd, &file.path)?
                    .to_string_lossy()
                    .into_owned(),
            )
        }
        FolderBase::TempDir => None,
    }
}

fn check_read_rules(
    read_rules: &BTreeMap<String, Action>,
    cwd: &Path,
    authorized_worktree: Option<&Path>,
    path: &str,
) -> Option<(Action, String)> {
    let mut places = Places::with_authorized_worktree(cwd, authorized_worktree);
    let place = places.find(path);
    let compiled = places.compile(read_rules);
    compiled
        .judge(&mut places, &place)
        .into_iter()
        .filter_map(|judgement| judgement.rule)
        .filter(|(_, action)| *action != Action::Allow)
        .max_by_key(|(_, action)| action_precedence(*action))
        .map(|(pattern, action)| (action, pattern.to_owned()))
}

fn read_regular_shell_file(
    path: &str,
    cwd: &Path,
    visited: &mut BTreeSet<PathBuf>,
) -> Result<String, String> {
    let full = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cwd.join(path)
    };
    let meta = std::fs::metadata(&full).map_err(|_| {
        format!(
            "the shell file `{path}` does not exist or cannot be read; write the commands \
             directly or verify the file path"
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "`{path}` is not a regular file; write the commands directly"
        ));
    }
    if meta.len() > MAX_SHELL_FILE_BYTES {
        return Err(format!(
            "`{path}` exceeds the {MAX_SHELL_FILE_BYTES}-byte analysis limit for sourced files; \
             run only the needed commands directly"
        ));
    }
    let canonical = std::fs::canonicalize(&full).unwrap_or_else(|_| full.clone());
    if !visited.insert(canonical) {
        return Err(format!(
            "circular shell file inclusion involving `{path}`; write the commands directly"
        ));
    }
    let file = std::fs::File::open(&full).map_err(|_| {
        format!(
            "the shell file `{path}` does not exist or cannot be read; write the commands \
             directly or verify the file path"
        )
    })?;
    let mut bytes = Vec::new();
    std::io::Read::take(file, MAX_SHELL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| {
            format!("the shell file `{path}` could not be read; write the commands directly")
        })?;
    if bytes.len() as u64 > MAX_SHELL_FILE_BYTES {
        return Err(format!(
            "`{path}` exceeds the {MAX_SHELL_FILE_BYTES}-byte analysis limit for sourced files; \
             run only the needed commands directly"
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        format!(
            "the shell file `{path}` could not be read as UTF-8 text; write the commands directly"
        )
    })
}

/// Resolve a parser-proven [`KnownRedirectionFolder`] into either an exact path or a directory
/// path ready for `Places`.
pub enum ResolvedRedirectionTarget {
    /// Exact static path (for example `~/out.log` or `"$HOME/out.log"` or `"$PWD/out.log"`).
    ExactPath(String),
    /// Known containing folder (for example `/tmp` for `/tmp/out-$$.log`).
    KnownFolder(String),
}

pub fn resolve_redirection_folder(
    folder: &KnownRedirectionFolder,
    cwd: &Path,
) -> Option<ResolvedRedirectionTarget> {
    match &folder.base {
        FolderBase::Literal(dir) => {
            if Path::new(dir).is_relative() && folder.cwd_may_change {
                return None;
            }
            Some(ResolvedRedirectionTarget::KnownFolder(dir.clone()))
        }
        FolderBase::Home => {
            let home = abs_env_dir("HOME")?;
            if let Some(exact) = &folder.exact_relative_path {
                Some(ResolvedRedirectionTarget::ExactPath(
                    join_relative(&home, exact)?.to_string_lossy().into_owned(),
                ))
            } else {
                let target = if folder.subpath.is_empty() {
                    home
                } else {
                    join_relative(&home, &folder.subpath)?
                };
                Some(ResolvedRedirectionTarget::KnownFolder(
                    target.to_string_lossy().into_owned(),
                ))
            }
        }
        FolderBase::Pwd => {
            if !cwd.is_absolute() || folder.cwd_may_change {
                return None;
            }
            if let Some(exact) = &folder.exact_relative_path {
                Some(ResolvedRedirectionTarget::ExactPath(
                    join_relative(cwd, exact)?.to_string_lossy().into_owned(),
                ))
            } else {
                let target = if folder.subpath.is_empty() {
                    cwd.to_path_buf()
                } else {
                    join_relative(cwd, &folder.subpath)?
                };
                Some(ResolvedRedirectionTarget::KnownFolder(
                    target.to_string_lossy().into_owned(),
                ))
            }
        }
        FolderBase::TempDir => {
            let dir = match std::env::var_os("TMPDIR") {
                Some(val) if !val.is_empty() => {
                    let path = PathBuf::from(val);
                    if !path.is_absolute() {
                        return None;
                    }
                    path
                }
                _ => PathBuf::from("/tmp"),
            };
            Some(ResolvedRedirectionTarget::KnownFolder(
                dir.to_string_lossy().into_owned(),
            ))
        }
    }
}

fn abs_env_dir(name: &str) -> Option<PathBuf> {
    let val = std::env::var_os(name)?;
    let path = PathBuf::from(val);
    path.is_absolute().then_some(path)
}
