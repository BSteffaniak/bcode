//! Definite-assignment and known-folder analysis for shell commands.
//!
//! Tracks only variables that the same shell program has definitely assigned to a small finite set
//! of static values (or a `mktemp` path) on every execution path reaching the current statement.
//! Unassigned environment variables, shell-maintained variables, and dynamically computed values
//! are never resolved here.

use super::{argument_shape, literal, parse, variables};
use bcode_shell_command_analysis_models::{ShellDialect, ShellSourceSpan};
use brush_parser::ParserOptions;
use brush_parser::ast;
use brush_parser::word::{
    Parameter, ParameterExpr, SpecialParameter, TildeExpr, WordPiece, WordPieceWithSource,
};
use std::collections::{BTreeMap, BTreeSet};

/// Maximum distinct values tracked for a single variable.
const MAX_VALUES: usize = 8;

/// Maximum distinct resolved strings produced from one word.
const MAX_EXPANSIONS: usize = 8;

/// Shell-maintained variables whose values change outside ordinary assignments.
const SHELL_MAINTAINED: &[&str] = &[
    "_",
    "REPLY",
    "MAPFILE",
    "OPTARG",
    "COPROC",
    "DIRSTACK",
    "FUNCNAME",
    "IFS",
    "PS0",
    "PS1",
    "PS2",
    "PS3",
    "PS4",
    "PWD",
    "OLDPWD",
    "RANDOM",
    "SRANDOM",
    "LINENO",
    "SECONDS",
    "EPOCHSECONDS",
    "EPOCHREALTIME",
];

const SHELL_MAINTAINED_PREFIXES: &[&str] = &["BASH_", "COMP_", "READLINE_"];

/// Base directory of a parser-proven redirection folder or static sourced shell file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderBase {
    /// A literal directory path (absolute like `"/tmp"` or relative like `"target"` or `"."`).
    Literal(String),
    /// The user's home directory (`$HOME` / `~`), emitted only when the program does not assign
    /// `HOME` or any unknown variable name.
    Home,
    /// The initial session working directory (`$PWD`), emitted only when the program does not
    /// assign `PWD` or run `cd`/`pushd`/`popd`.
    Pwd,
    /// The temporary directory (`${TMPDIR:-/tmp}`) used by `mktemp`, emitted only when the program
    /// does not assign `TMPDIR` or any unknown variable name.
    TempDir,
}

/// A dynamic redirection target whose containing folder is proven without path traversal.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct KnownRedirectionFolder {
    /// Source span of the redirection, matching [`ShellRedirection::span`].
    pub span: ShellSourceSpan,
    /// Base directory of the target.
    pub base: FolderBase,
    /// Subdirectory path below `base`, free of `..` components (may be empty).
    pub subpath: String,
    /// Whether `cd`, `pushd`, or `popd` appears in the program.
    pub cwd_may_change: bool,
    /// When the full path below `base` is statically known (for example `~/out.log` or
    /// `"$HOME/out.log"`), the exact relative path under `base`.
    pub exact_relative_path: Option<String>,
    /// Literal filename prefix before the first dynamic piece in the leaf (e.g. `"out-"` in
    /// `"$PWD/out-$?"`), used to match potential pre-existing symlinks in the containing directory.
    pub leaf_prefix: String,
    /// Literal filename suffix after the last dynamic piece when no `/` follows (e.g. `".log"` in
    /// `"/tmp/test-$$.log"`).
    pub leaf_suffix: String,
    /// Whether a `/` follows a dynamic piece (e.g. `"/tmp/$x/out.log"`), so an intermediate
    /// directory component is dynamic.
    pub has_dynamic_subdir: bool,
    /// Whether the target lies directly inside a freshly created, success-guarded `mktemp -d`
    /// directory that cannot contain pre-existing symlinks.
    pub fresh_mktemp_dir: bool,
    /// Whether a prior non-builtin command in the same program could have created a symlink before
    /// this redirection executes.
    pub prior_may_create_symlink: bool,
}

/// A `source`/`.` command or shell `< file` stdin redirection appearing before any potentially
/// file-mutating command and naming a statically resolvable path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticShellFile {
    /// Source span of the command or shell that produced `DynamicShellSource`.
    pub span: ShellSourceSpan,
    /// Full source span of the `source`/`.` command itself (for inlining when `sourced` is true).
    pub command_span: ShellSourceSpan,
    /// Base directory for resolving `path`.
    pub base: FolderBase,
    /// File path (relative to `base` when `base` is not `Literal`, or as written for `Literal`).
    pub path: String,
    /// Whether the script executes in POSIX `sh` mode (`true`) or Bash mode (`false`).
    pub posix: bool,
    /// Whether the file is sourced into the current shell (`source`/`.`) rather than passed on
    /// stdin to a child shell (`sh < file`).
    pub sourced: bool,
    /// Optional execution working directory override from `env -C`/`--chdir` when executing a
    /// child shell script. Relative nested sources and redirections inside the script execute in
    /// this directory.
    pub exec_chdir: Option<String>,
}

/// Parser-owned dynamic target facts used by policy evaluation alongside `ShellAnalysis`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DynamicTargetInfo {
    /// Dynamic redirections whose containing folder (or exact path under `$HOME`/`$PWD`) is known.
    pub known_redirection_folders: Vec<KnownRedirectionFolder>,
    /// Static `source`/`.` files and shell `< file` scripts safe to inspect on disk.
    pub static_shell_files: Vec<StaticShellFile>,
}

/// Parent directory produced by a reviewed `$(mktemp ...)` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MktempDir {
    /// Explicit parent directory from template, `-p`, or `--tmpdir=DIR`.
    Explicit(String),
    /// Default temporary directory (`${TMPDIR:-/tmp}`).
    Default,
}

/// Tracked state of a variable assigned from `$(mktemp ...)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MktempVar {
    /// Parent directory of the created temporary entry.
    pub dir: MktempDir,
    /// Whether `mktemp -d` created a fresh directory.
    pub is_dir: bool,
    /// Whether control flow guarantees `mktemp` exited 0 (so the variable cannot be empty).
    pub guaranteed_non_empty: bool,
}

/// Definite static values of variables set by the current shell program at the current point.
#[derive(Clone, Default)]
pub struct DefiniteEnv {
    values: BTreeMap<String, BTreeSet<String>>,
    /// Variables holding a `mktemp` result inside an explicit or default temp directory.
    mktemp_dirs: BTreeMap<String, MktempVar>,
}

impl DefiniteEnv {
    fn is_trackable(name: &str) -> bool {
        variables::is_name(name)
            && !SHELL_MAINTAINED.contains(&name)
            && !SHELL_MAINTAINED_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
    }

    pub fn values_of(&self, name: &str) -> Option<&BTreeSet<String>> {
        self.values.get(name)
    }

    pub fn set_values(&mut self, name: &str, values: BTreeSet<String>) {
        self.mktemp_dirs.remove(name);
        if Self::is_trackable(name) && !values.is_empty() && values.len() <= MAX_VALUES {
            self.values.insert(name.to_owned(), values);
        } else {
            self.values.remove(name);
        }
    }

    pub fn append_values(&mut self, name: &str, suffixes: &BTreeSet<String>) {
        let Some(existing) = self.values.get(name) else {
            self.kill(name);
            return;
        };
        let mut combined = BTreeSet::new();
        for prefix in existing {
            for suffix in suffixes {
                if combined.len() >= MAX_VALUES {
                    self.kill(name);
                    return;
                }
                combined.insert(format!("{prefix}{suffix}"));
            }
        }
        self.set_values(name, combined);
    }

    pub fn set_mktemp(&mut self, name: &str, dir: MktempDir, is_dir: bool) {
        self.values.remove(name);
        if Self::is_trackable(name) {
            self.mktemp_dirs.insert(
                name.to_owned(),
                MktempVar {
                    dir,
                    is_dir,
                    guaranteed_non_empty: false,
                },
            );
        } else {
            self.mktemp_dirs.remove(name);
        }
    }

    /// Record that `name` is guaranteed non-empty along the current path (e.g. after `&&`,
    /// `|| exit`, or `if tmp=$(mktemp ...); then`).
    pub fn mark_mktemp_non_empty(&mut self, name: &str) {
        if let Some(var) = self.mktemp_dirs.get_mut(name) {
            var.guaranteed_non_empty = true;
        }
    }

    pub fn kill(&mut self, name: &str) {
        self.values.remove(name);
        self.mktemp_dirs.remove(name);
    }

    pub fn kill_many(&mut self, names: &BTreeSet<String>) {
        for name in names {
            self.kill(name);
        }
    }

    pub fn kill_all(&mut self) {
        self.values.clear();
        self.mktemp_dirs.clear();
    }

    /// Merge two control-flow paths conservatively: keep a variable only when it is definitely
    /// assigned on both paths and the union of its values stays bounded.
    pub fn join(&mut self, other: &Self) {
        let mut next_values = BTreeMap::new();
        for (name, left) in &self.values {
            if let Some(right) = other.values.get(name) {
                let mut union = left.clone();
                union.extend(right.iter().cloned());
                if union.len() <= MAX_VALUES {
                    next_values.insert(name.clone(), union);
                }
            }
        }
        self.values = next_values;

        let mut next_mktemp = BTreeMap::new();
        for (name, left) in &self.mktemp_dirs {
            if let Some(right) = other.mktemp_dirs.get(name)
                && left.dir == right.dir
            {
                next_mktemp.insert(
                    name.clone(),
                    MktempVar {
                        dir: left.dir.clone(),
                        is_dir: left.is_dir && right.is_dir,
                        guaranteed_non_empty: left.guaranteed_non_empty
                            && right.guaranteed_non_empty,
                    },
                );
            }
        }
        self.mktemp_dirs = next_mktemp;
    }

    /// Resolve a shell word to a bounded set of exact static strings using only variables
    /// definitely set by this program.
    ///
    /// Returns `None` if any piece depends on an unassigned variable, a dynamic expansion,
    /// an unquoted glob/brace/tilde, or an unquoted variable when `ifs_safe` is false or a value
    /// could split/glob.
    pub fn resolve_word(
        &self,
        pieces: &[WordPieceWithSource],
        quoted: bool,
        ifs_safe: bool,
    ) -> Option<Vec<String>> {
        if !quoted && (literal::has_pattern(pieces) || literal::has_brace_list(pieces)) {
            return None;
        }
        let mut results = vec![String::new()];
        self.resolve_pieces(pieces, quoted, ifs_safe, &mut results)?;
        let deduped: BTreeSet<String> = results.into_iter().collect();
        (!deduped.is_empty() && deduped.len() <= MAX_EXPANSIONS)
            .then(|| deduped.into_iter().collect())
    }

    fn resolve_pieces(
        &self,
        pieces: &[WordPieceWithSource],
        quoted: bool,
        ifs_safe: bool,
        results: &mut Vec<String>,
    ) -> Option<()> {
        for piece in pieces {
            match &piece.piece {
                WordPiece::Text(text) => {
                    if !quoted && text.starts_with('~') && results.iter().all(String::is_empty) {
                        return None;
                    }
                    let text = if quoted {
                        text.replace("\\\n", "")
                    } else {
                        text.clone()
                    };
                    for item in results.iter_mut() {
                        item.push_str(&text);
                    }
                }
                WordPiece::SingleQuotedText(text) => {
                    for item in results.iter_mut() {
                        item.push_str(text);
                    }
                }
                WordPiece::EscapeSequence(_) | WordPiece::AnsiCQuotedText(_) => {
                    let text = literal::value(std::slice::from_ref(piece), quoted)?;
                    for item in results.iter_mut() {
                        item.push_str(&text);
                    }
                }
                WordPiece::DoubleQuotedSequence(nested)
                | WordPiece::GettextDoubleQuotedSequence(nested) => {
                    self.resolve_pieces(nested, true, ifs_safe, results)?;
                }
                WordPiece::ParameterExpansion(expr) => {
                    let vals = self.resolve_parameter(expr, quoted, ifs_safe)?;
                    if results.len().saturating_mul(vals.len()) > MAX_EXPANSIONS {
                        return None;
                    }
                    let mut next = Vec::with_capacity(results.len() * vals.len());
                    for prefix in results.iter() {
                        for val in vals {
                            next.push(format!("{prefix}{val}"));
                        }
                    }
                    *results = next;
                }
                _ => return None,
            }
        }
        Some(())
    }

    fn resolve_parameter(
        &self,
        expr: &ParameterExpr,
        quoted: bool,
        ifs_safe: bool,
    ) -> Option<&BTreeSet<String>> {
        let name = match expr {
            ParameterExpr::Parameter {
                parameter: Parameter::Named(name),
                indirect: false,
            }
            | ParameterExpr::UseDefaultValues {
                parameter: Parameter::Named(name),
                indirect: false,
                ..
            } => name.as_str(),
            _ => return None,
        };
        let vals = self.values.get(name)?;
        if matches!(expr, ParameterExpr::UseDefaultValues { .. })
            && vals.iter().any(String::is_empty)
        {
            return None;
        }
        if !quoted {
            if !ifs_safe {
                return None;
            }
            if !vals.iter().all(|v| is_unquoted_single_word(v)) {
                return None;
            }
        }
        Some(vals)
    }

    /// Resolve a word that names a static file path under `Literal`, `Home`, or `Pwd`.
    ///
    /// Used for `source <file>` and `sh < <file>` paths. Returns `(FolderBase, path)` when the
    /// complete path is statically determined.
    pub fn resolve_static_file_path(
        &self,
        pieces: &[WordPieceWithSource],
        known: &variables::Variables,
        cwd_may_change: bool,
    ) -> Option<(FolderBase, String)> {
        if literal::has_pattern(pieces) || literal::has_brace_list(pieces) {
            return None;
        }
        if let Some(resolved) = self.resolve_word(pieces, false, !known.splits)
            && let [single] = resolved.as_slice()
            && !single.is_empty()
        {
            return Some((FolderBase::Literal(String::new()), single.clone()));
        }
        let folder = self.resolve_known_folder(
            pieces,
            known,
            cwd_may_change,
            false,
            ShellSourceSpan::default(),
        )?;
        let exact = folder.exact_relative_path?;
        match folder.base {
            FolderBase::Home | FolderBase::Pwd => Some((folder.base, exact)),
            FolderBase::Literal(_) | FolderBase::TempDir => None,
        }
    }

    /// Determine whether a dynamic redirection target word is proven to lie inside a known folder
    /// (or name an exact file under `$HOME`/`$PWD`) without `..` traversal.
    pub fn resolve_known_folder(
        &self,
        pieces: &[WordPieceWithSource],
        known: &variables::Variables,
        cwd_may_change: bool,
        prior_may_create_symlink: bool,
        span: ShellSourceSpan,
    ) -> Option<KnownRedirectionFolder> {
        if literal::has_pattern(pieces) || literal::has_brace_list(pieces) {
            return None;
        }
        let mut state = FolderState {
            base: None,
            fixed_prefix: String::new(),
            saw_safe_dynamic: false,
            trailing_literal: String::new(),
            has_dynamic_subdir: false,
            fresh_mktemp_dir: false,
            mktemp_seen_slash: false,
            cwd_may_change,
            prior_may_create_symlink,
        };
        self.walk_folder_pieces(pieces, false, known, &mut state)?;
        state.finish(span)
    }

    fn walk_folder_pieces(
        &self,
        pieces: &[WordPieceWithSource],
        quoted: bool,
        known: &variables::Variables,
        state: &mut FolderState,
    ) -> Option<()> {
        for piece in pieces {
            match &piece.piece {
                WordPiece::DoubleQuotedSequence(nested)
                | WordPiece::GettextDoubleQuotedSequence(nested) => {
                    self.walk_folder_pieces(nested, true, known, state)?;
                }
                WordPiece::Text(_)
                | WordPiece::SingleQuotedText(_)
                | WordPiece::EscapeSequence(_)
                | WordPiece::AnsiCQuotedText(_) => {
                    let text = literal::value(std::slice::from_ref(piece), quoted)?;
                    state.push_literal(&text)?;
                }
                WordPiece::TildeExpansion(tilde) => {
                    if !matches!(tilde, TildeExpr::Home)
                        || state.base.is_some()
                        || !state.fixed_prefix.is_empty()
                        || state.saw_safe_dynamic
                        || known.any
                        || known.is_assigned("HOME")
                    {
                        return None;
                    }
                    state.base = Some(FolderBase::Home);
                }
                WordPiece::ArithmeticExpression(_) => {
                    state.note_dynamic();
                }
                WordPiece::ParameterExpansion(expr) => {
                    self.walk_folder_param(expr, quoted, known, state)?;
                }
                _ => return None,
            }
        }
        Some(())
    }

    fn walk_folder_param(
        &self,
        expr: &ParameterExpr,
        quoted: bool,
        known: &variables::Variables,
        state: &mut FolderState,
    ) -> Option<()> {
        if is_numeric_param(expr) {
            state.note_dynamic();
            return Some(());
        }
        let ParameterExpr::Parameter {
            parameter: Parameter::Named(name),
            indirect: false,
        } = expr
        else {
            return None;
        };
        let at_start =
            state.base.is_none() && state.fixed_prefix.is_empty() && !state.saw_safe_dynamic;
        if at_start && quoted {
            if name == "HOME" && !known.any && !known.is_assigned("HOME") {
                state.base = Some(FolderBase::Home);
                return Some(());
            }
            if name == "PWD" && !known.any && !known.is_assigned("PWD") && !state.cwd_may_change {
                state.base = Some(FolderBase::Pwd);
                return Some(());
            }
            if let Some(mktemp) = self.mktemp_dirs.get(name) {
                if !mktemp.guaranteed_non_empty {
                    // Unconditional execution after `mktemp` may leave the variable empty if
                    // `mktemp` fails, turning `"$tmp/out.log"` into `"/out.log"`.
                    return None;
                }
                state.base = Some(match &mktemp.dir {
                    MktempDir::Default => {
                        if known.any || known.is_assigned("TMPDIR") {
                            return None;
                        }
                        FolderBase::TempDir
                    }
                    MktempDir::Explicit(dir) => FolderBase::Literal(dir.clone()),
                });
                state.saw_safe_dynamic = true;
                state.fresh_mktemp_dir = mktemp.is_dir && !state.prior_may_create_symlink;
                return Some(());
            }
        }
        // Single definitely-assigned value.
        if let Some(vals) = self.values.get(name) {
            if !quoted && (known.splits || !vals.iter().all(|v| is_unquoted_single_word(v))) {
                return None;
            }
            if let [single] = vals.iter().collect::<Vec<_>>().as_slice() {
                state.push_literal(single)?;
                return Some(());
            }
            // Multiple finite values without `/` or `..` act as a safe filename component.
            if vals.iter().all(|v| is_safe_filename_segment(v)) {
                state.note_dynamic();
                return Some(());
            }
            return None;
        }
        // Variable proven by whole-program analysis to hold only safe filename characters
        // (e.g. numbers, `{1..3}` ranges) set by this program.
        if (quoted || !known.splits) && known.is_safe_filename_var(name) {
            state.note_dynamic();
            return Some(());
        }
        None
    }
}

#[allow(clippy::struct_excessive_bools)]
struct FolderState {
    base: Option<FolderBase>,
    fixed_prefix: String,
    saw_safe_dynamic: bool,
    trailing_literal: String,
    has_dynamic_subdir: bool,
    fresh_mktemp_dir: bool,
    mktemp_seen_slash: bool,
    cwd_may_change: bool,
    prior_may_create_symlink: bool,
}

impl FolderState {
    fn note_dynamic(&mut self) {
        self.saw_safe_dynamic = true;
        self.trailing_literal.clear();
    }

    fn push_literal(&mut self, text: &str) -> Option<()> {
        if self.saw_safe_dynamic {
            if text.contains("..") || text.contains('\\') {
                return None;
            }
            if self.fresh_mktemp_dir && !self.mktemp_seen_slash {
                if let Some(rest) = text.strip_prefix('/') {
                    self.mktemp_seen_slash = true;
                    if rest.contains('/') {
                        self.has_dynamic_subdir = true;
                    }
                    self.trailing_literal.push_str(rest);
                    return Some(());
                }
                self.fresh_mktemp_dir = false;
            }
            if text.contains('/') {
                self.has_dynamic_subdir = true;
            }
            self.trailing_literal.push_str(text);
        } else {
            self.fixed_prefix.push_str(text);
        }
        Some(())
    }

    fn make_folder(
        &self,
        span: ShellSourceSpan,
        base: FolderBase,
        subpath: String,
        exact_relative_path: Option<String>,
        (leaf_prefix, leaf_suffix): (String, String),
        fresh_mktemp_dir: bool,
    ) -> KnownRedirectionFolder {
        let has_dynamic_subdir = exact_relative_path.is_none() && self.has_dynamic_subdir;
        KnownRedirectionFolder {
            span,
            base,
            subpath,
            cwd_may_change: self.cwd_may_change,
            exact_relative_path,
            leaf_prefix,
            leaf_suffix,
            has_dynamic_subdir,
            fresh_mktemp_dir,
            prior_may_create_symlink: self.prior_may_create_symlink,
        }
    }

    fn finish(self, span: ShellSourceSpan) -> Option<KnownRedirectionFolder> {
        if !self.saw_safe_dynamic {
            let base = self.base.clone()?;
            // Must be strictly below `$HOME` or `$PWD` (e.g., `~/out.log`, `"$HOME/out.log"`).
            // Collapse repeated leading separators (`$PWD//secret/file`) to preserve shell path
            // semantics so downstream `Path::join` can never discard the base directory.
            let relative = self.fixed_prefix.strip_prefix('/')?.trim_start_matches('/');
            if relative.is_empty() {
                return None;
            }
            return Some(self.make_folder(
                span,
                base,
                String::new(),
                Some(relative.to_owned()),
                (String::new(), String::new()),
                false,
            ));
        }
        let leaf_suffix = if self.has_dynamic_subdir {
            String::new()
        } else {
            self.trailing_literal.clone()
        };
        let fresh_mktemp_dir = self.fresh_mktemp_dir && !self.has_dynamic_subdir;
        match &self.base {
            Some(FolderBase::TempDir) => Some(self.make_folder(
                span,
                FolderBase::TempDir,
                String::new(),
                None,
                (String::new(), leaf_suffix),
                fresh_mktemp_dir,
            )),
            Some(base @ (FolderBase::Home | FolderBase::Pwd)) => {
                let relative = self.fixed_prefix.strip_prefix('/')?.trim_start_matches('/');
                let (subpath, leaf_prefix) = relative.rfind('/').map_or_else(
                    || (String::new(), relative.to_owned()),
                    |slash| {
                        (
                            relative[..slash].trim_start_matches('/').to_owned(),
                            relative[slash + 1..].to_owned(),
                        )
                    },
                );
                if has_parent_component(&subpath) {
                    return None;
                }
                Some(self.make_folder(
                    span,
                    base.clone(),
                    subpath,
                    None,
                    (leaf_prefix, leaf_suffix),
                    false,
                ))
            }
            Some(FolderBase::Literal(dir)) => Some(self.make_folder(
                span,
                FolderBase::Literal(dir.clone()),
                String::new(),
                None,
                (String::new(), leaf_suffix),
                fresh_mktemp_dir,
            )),
            None => {
                if let Some(slash) = self.fixed_prefix.rfind('/') {
                    let dir = if slash == 0 {
                        "/"
                    } else {
                        &self.fixed_prefix[..slash]
                    };
                    let leaf_prefix = self.fixed_prefix[slash + 1..].to_owned();
                    Some(self.make_folder(
                        span,
                        FolderBase::Literal(dir.to_owned()),
                        String::new(),
                        None,
                        (leaf_prefix, leaf_suffix),
                        false,
                    ))
                } else if !self.cwd_may_change && !self.fixed_prefix.is_empty() {
                    Some(self.make_folder(
                        span,
                        FolderBase::Literal(".".to_owned()),
                        String::new(),
                        None,
                        (self.fixed_prefix.clone(), leaf_suffix),
                        false,
                    ))
                } else {
                    None
                }
            }
        }
    }
}

fn has_parent_component(path: &str) -> bool {
    path.split('/').any(|part| part == "..")
}

/// Whether a string is a single unquoted shell word (non-empty, no whitespace/glob/brace/tilde).
pub fn is_unquoted_single_word(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('~')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./:@%+,=".contains(&byte))
}

/// Whether a string is safe inside a filename without changing its containing directory.
pub fn is_safe_filename_segment(value: &str) -> bool {
    !value.contains('/')
        && !value.contains('\\')
        && !value.contains("..")
        && !value.starts_with('~')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:@%+,=".contains(&byte))
}

const fn is_numeric_param(expr: &ParameterExpr) -> bool {
    matches!(
        expr,
        ParameterExpr::ParameterLength { .. }
            | ParameterExpr::Parameter {
                parameter: Parameter::Special(
                    SpecialParameter::PositionalParameterCount
                        | SpecialParameter::LastExitStatus
                        | SpecialParameter::ProcessId
                        | SpecialParameter::LastBackgroundProcessId
                ),
                indirect: false,
            }
    )
}

/// Inspect whether `pieces` is `$(mktemp ...)` with reviewed arguments, returning its parent
/// directory and whether `-d` creates a directory.
pub fn mktemp_directory(
    pieces: &[WordPieceWithSource],
    dialect: ShellDialect,
    options: &ParserOptions,
) -> Option<(MktempDir, bool)> {
    let source = match pieces {
        [piece] => match &piece.piece {
            WordPiece::DoubleQuotedSequence(nested) => {
                return mktemp_directory(nested, dialect, options);
            }
            WordPiece::CommandSubstitution(source) => source,
            _ => return None,
        },
        _ => return None,
    };
    let program = parse(dialect, source, options).ok()?;
    let [ast::CompoundList(items)] = program.complete_commands.as_slice() else {
        return None;
    };
    let [ast::CompoundListItem(list, ast::SeparatorOperator::Sequence)] = items.as_slice() else {
        return None;
    };
    let [ast::Command::Simple(command)] = list.first.seq.as_slice() else {
        return None;
    };
    if !list.additional.is_empty()
        || command.prefix.is_some()
        || command
            .word_or_name
            .as_ref()
            .is_none_or(|name| name.value != variables::KNOWN_COMMAND)
    {
        return None;
    }
    parse_mktemp_args(command, options)
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum MktempMode {
    #[default]
    File,
    Dir,
    DryRun,
}

#[derive(Default)]
struct MktempArgState {
    explicit_dir: Option<String>,
    expect_dir: bool,
    saw_template: bool,
    mode: MktempMode,
}

fn parse_mktemp_args(
    command: &ast::SimpleCommand,
    options: &ParserOptions,
) -> Option<(MktempDir, bool)> {
    let mut state = MktempArgState::default();
    for item in command.suffix.iter().flat_map(|suffix| &suffix.0) {
        let ast::CommandPrefixOrSuffixItem::Word(word) = item else {
            return None;
        };
        let word_pieces = super::word_pieces::parse(&word.value, false, options).ok()?;
        let rendered = literal::rendered(&word_pieces);
        if rendered == "--" || rendered.starts_with("--h") || rendered.starts_with("--v") {
            return None;
        }
        if state.expect_dir {
            let dir = literal::value(&word_pieces, false)?;
            if dir.is_empty() || dir.contains("..") || dir.starts_with('~') {
                return None;
            }
            if state.explicit_dir.is_some() {
                return None;
            }
            state.explicit_dir = Some(dir);
            state.expect_dir = false;
            continue;
        }
        if let Some(static_arg) = literal::value(&word_pieces, false) {
            apply_mktemp_static_arg(&static_arg, &mut state)?;
            continue;
        }
        if !state.saw_template && state.explicit_dir.is_none() && is_tmpdir_template(&word_pieces) {
            state.saw_template = true;
            continue;
        }
        return None;
    }
    (!state.expect_dir).then(|| {
        (
            state
                .explicit_dir
                .map_or(MktempDir::Default, MktempDir::Explicit),
            state.mode == MktempMode::Dir,
        )
    })
}

fn apply_mktemp_static_arg(static_arg: &str, state: &mut MktempArgState) -> Option<()> {
    if static_arg == "-p" {
        if state.saw_template || state.explicit_dir.is_some() {
            return None;
        }
        state.expect_dir = true;
        return Some(());
    }
    if let Some(dir) = static_arg.strip_prefix("--tmpdir=") {
        if state.saw_template
            || state.explicit_dir.is_some()
            || dir.is_empty()
            || dir.contains("..")
            || dir.starts_with('~')
        {
            return None;
        }
        state.explicit_dir = Some(dir.to_owned());
        return Some(());
    }
    if let Some(dir) = static_arg.strip_prefix("-p")
        && !dir.is_empty()
    {
        if state.saw_template
            || state.explicit_dir.is_some()
            || dir.contains("..")
            || dir.starts_with('~')
        {
            return None;
        }
        state.explicit_dir = Some(dir.to_owned());
        return Some(());
    }
    if static_arg.starts_with('-') {
        // Reject flags after a template, bare `--tmpdir` (optional-arg ambiguity), `-t`
        // (GNU vs BSD divergence), and any unknown option.
        if state.saw_template
            || static_arg.len() < 2
            || !static_arg
                .chars()
                .skip(1)
                .all(|ch| matches!(ch, 'd' | 'u' | 'q'))
        {
            return None;
        }
        if static_arg.contains('u') {
            state.mode = MktempMode::DryRun;
        } else if static_arg.contains('d') && state.mode != MktempMode::DryRun {
            state.mode = MktempMode::Dir;
        }
        return Some(());
    }
    if state.saw_template
        || static_arg.is_empty()
        || static_arg.contains("..")
        || static_arg.starts_with('~')
    {
        return None;
    }
    state.saw_template = true;
    if let Some(slash) = static_arg.rfind('/') {
        // Combining `-p DIR` / `--tmpdir=DIR` with a template containing `/` is rejected by GNU mktemp.
        if state.explicit_dir.is_some() {
            return None;
        }
        let dir = if slash == 0 {
            "/"
        } else {
            &static_arg[..slash]
        };
        state.explicit_dir = Some(dir.to_owned());
    } else if state.explicit_dir.is_none() {
        // GNU `mktemp` resolves a slashless explicit template (e.g. `mktemp -d bcode.XXXX`)
        // relative to the current working directory, NOT `$TMPDIR`.
        state.explicit_dir = Some(".".to_owned());
    }
    Some(())
}

fn is_tmpdir_template(pieces: &[WordPieceWithSource]) -> bool {
    let inner = match pieces {
        [
            WordPieceWithSource {
                piece: WordPiece::DoubleQuotedSequence(nested),
                ..
            },
        ] => nested.as_slice(),
        other => other,
    };
    let [first, rest @ ..] = inner else {
        return false;
    };
    let is_tmpdir = matches!(
        &first.piece,
        WordPiece::ParameterExpansion(
            ParameterExpr::Parameter {
                parameter: Parameter::Named(name),
                indirect: false,
            }
            | ParameterExpr::UseDefaultValues {
                parameter: Parameter::Named(name),
                indirect: false,
                ..
            }
        ) if name == "TMPDIR"
    );
    if !is_tmpdir {
        return false;
    }
    let Some(suffix) = literal::value(rest, true) else {
        return false;
    };
    suffix.starts_with('/') && !suffix.contains("..") && !suffix[1..].contains('/')
}

/// Conservatively collect all variable names that might be assigned inside `list`.
///
/// Sets `any_unknown` when a construct could assign an unknown variable name (such as `eval`,
/// `source`, or a dynamic builtin target). When `loop_var` is `Some((name, values))`, a command
/// whose raw executable is a simple reference to `name` is checked against `values` instead of
/// immediately setting `any_unknown`.
pub fn collect_assigned_in_list(
    list: &ast::CompoundList,
    loop_var: Option<(&str, &BTreeSet<String>)>,
    names: &mut BTreeSet<String>,
    any_unknown: &mut bool,
) {
    for ast::CompoundListItem(and_or, _) in &list.0 {
        for (_, pipeline) in and_or {
            for command in &pipeline.seq {
                collect_assigned_in_command(command, loop_var, names, any_unknown);
            }
        }
    }
}

fn is_assigning_builtin_name(name: &str) -> bool {
    matches!(
        name,
        "eval"
            | "."
            | "source"
            | "read"
            | "mapfile"
            | "readarray"
            | "printf"
            | "getopts"
            | "unset"
            | "declare"
            | "typeset"
            | "local"
            | "export"
            | "readonly"
            | "command"
            | "builtin"
            | "wait"
            | "let"
    )
}

fn word_may_assign_variable(raw: &str) -> bool {
    raw.contains("$((") || raw.contains(":=") || (raw.contains("${") && raw.contains('='))
}

fn is_simple_var_ref(raw: &str, name: &str) -> bool {
    let trimmed = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    trimmed.strip_prefix('$').is_some_and(|rest| {
        rest == name
            || rest
                .strip_prefix('{')
                .and_then(|inner| inner.strip_suffix('}'))
                == Some(name)
    })
}

fn collect_assigned_in_command(
    command: &ast::Command,
    loop_var: Option<(&str, &BTreeSet<String>)>,
    names: &mut BTreeSet<String>,
    any_unknown: &mut bool,
) {
    match command {
        ast::Command::Simple(simple) => {
            if let Some(prefix) = &simple.prefix {
                for item in &prefix.0 {
                    match item {
                        ast::CommandPrefixOrSuffixItem::AssignmentWord(assignment, word) => {
                            insert_assignment_name(&assignment.name, names);
                            if word_may_assign_variable(&word.value) {
                                *any_unknown = true;
                            }
                        }
                        ast::CommandPrefixOrSuffixItem::Word(word)
                            if word_may_assign_variable(&word.value) =>
                        {
                            *any_unknown = true;
                        }
                        _ => {}
                    }
                }
            }
            if let Some(word) = &simple.word_or_name {
                let raw = word.value.as_str();
                if word_may_assign_variable(raw) {
                    *any_unknown = true;
                }
                if is_assigning_builtin_name(raw) {
                    *any_unknown = true;
                } else if raw.contains(['$', '`']) {
                    let safe_loop_exec = loop_var.is_some_and(|(var_name, vals)| {
                        is_simple_var_ref(raw, var_name)
                            && vals.iter().all(|val| {
                                !is_assigning_builtin_name(val.rsplit('/').next().unwrap_or(val))
                            })
                    });
                    if !safe_loop_exec {
                        *any_unknown = true;
                    }
                }
                if matches!(raw, "cd" | "pushd" | "popd") {
                    names.insert("PWD".to_owned());
                    names.insert("OLDPWD".to_owned());
                }
            }
            if let Some(suffix) = &simple.suffix {
                for item in &suffix.0 {
                    match item {
                        ast::CommandPrefixOrSuffixItem::AssignmentWord(assignment, word) => {
                            insert_assignment_name(&assignment.name, names);
                            if word_may_assign_variable(&word.value) {
                                *any_unknown = true;
                            }
                        }
                        ast::CommandPrefixOrSuffixItem::Word(word)
                            if word_may_assign_variable(&word.value) =>
                        {
                            *any_unknown = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        ast::Command::Compound(compound, _) => {
            collect_assigned_in_compound(compound, loop_var, names, any_unknown);
        }
        ast::Command::Function(function) => {
            collect_assigned_in_compound(&function.body.0, loop_var, names, any_unknown);
        }
        ast::Command::ExtendedTest(_, _) => {}
    }
}

fn collect_assigned_in_compound(
    compound: &ast::CompoundCommand,
    loop_var: Option<(&str, &BTreeSet<String>)>,
    names: &mut BTreeSet<String>,
    any_unknown: &mut bool,
) {
    match compound {
        ast::CompoundCommand::Arithmetic(_) => *any_unknown = true,
        ast::CompoundCommand::ArithmeticForClause(clause) => {
            *any_unknown = true;
            collect_assigned_in_list(&clause.body.list, loop_var, names, any_unknown);
        }
        ast::CompoundCommand::BraceGroup(group) => {
            collect_assigned_in_list(&group.list, loop_var, names, any_unknown);
        }
        ast::CompoundCommand::Subshell(group) => {
            collect_assigned_in_list(&group.list, loop_var, names, any_unknown);
        }
        ast::CompoundCommand::ForClause(clause) => {
            names.insert(clause.variable_name.clone());
            collect_assigned_in_list(&clause.body.list, loop_var, names, any_unknown);
        }
        ast::CompoundCommand::CaseClause(clause) => {
            for item in &clause.cases {
                if let Some(cmd) = &item.cmd {
                    collect_assigned_in_list(cmd, loop_var, names, any_unknown);
                }
            }
        }
        ast::CompoundCommand::IfClause(clause) => {
            collect_assigned_in_list(&clause.condition, loop_var, names, any_unknown);
            collect_assigned_in_list(&clause.then, loop_var, names, any_unknown);
            if let Some(elses) = &clause.elses {
                for else_clause in elses {
                    if let Some(cond) = &else_clause.condition {
                        collect_assigned_in_list(cond, loop_var, names, any_unknown);
                    }
                    collect_assigned_in_list(&else_clause.body, loop_var, names, any_unknown);
                }
            }
        }
        ast::CompoundCommand::WhileClause(clause) | ast::CompoundCommand::UntilClause(clause) => {
            collect_assigned_in_list(&clause.0, loop_var, names, any_unknown);
            collect_assigned_in_list(&clause.1.list, loop_var, names, any_unknown);
        }
        ast::CompoundCommand::Coprocess(coproc) => {
            if let Some(name) = &coproc.name {
                names.insert(name.value.clone());
            }
            collect_assigned_in_command(&coproc.body, loop_var, names, any_unknown);
        }
    }
}

fn insert_assignment_name(name: &ast::AssignmentName, names: &mut BTreeSet<String>) {
    match name {
        ast::AssignmentName::VariableName(var) | ast::AssignmentName::ArrayElementName(var, _) => {
            names.insert(var.clone());
        }
    }
}

/// Whether `command` is a pure read-only test or no-op (`test`, `[`, `[[ ]]`, `:`, `true`)
/// with no command substitutions or output redirections, so a subsequent `source <file>` or
/// `sh < <file>` cannot have had its file created or modified earlier in the same shell program.
pub fn is_pure_preamble_command(
    executable: &str,
    has_output_redirect: bool,
    has_cmd_sub: bool,
) -> bool {
    !has_output_redirect && !has_cmd_sub && matches!(executable, "test" | "[" | ":" | "true")
}

/// Check if an AST word contains any command substitution or assignment default side-effect.
pub fn word_has_side_effect(pieces: &[WordPieceWithSource]) -> bool {
    let mut parts = Vec::new();
    if argument_shape::parts(pieces, false, &mut parts).is_err() {
        return true;
    }
    if parts
        .iter()
        .any(|part| matches!(part, argument_shape::Part::Default(..)))
    {
        return true;
    }
    pieces.iter().any(|piece| match &piece.piece {
        WordPiece::CommandSubstitution(_) | WordPiece::BackquotedCommandSubstitution(_) => true,
        WordPiece::DoubleQuotedSequence(nested)
        | WordPiece::GettextDoubleQuotedSequence(nested) => word_has_side_effect(nested),
        _ => false,
    })
}
