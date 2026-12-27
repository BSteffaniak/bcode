//! Repository operations.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use bcode_git_models::{
    Branch, ChangedFile, Commit, CommitMessageSource, DiffFile, DiffLineId, DiffLineKind,
    GitCommandRecord, HeadState, LineStats, RebaseTodoItem, ReflogEntry, Remote, RemoteBranch,
    RepoOperation, RepoPaths, ResetMode, StashEntry, StatusSnapshot, Submodule, Tag, Worktree,
};

use crate::diff::parse_unified_diff;
use crate::parse;
use crate::patch::{PatchDirection, build_patch};
use crate::{CommandLog, GitError, GitInvocation, GitRunner};

/// Pathspec matching no path, since git never tracks `.git`.
const HEADER_ONLY: &[&str] = &[".git"];

/// Makes git take paths as they are: `[id]` and `*` are names, not patterns. It is given per
/// command rather than to all of them, since hooks inherit it and may use patterns themselves.
const LITERAL_PATHS: &str = "--literal-pathspecs";

/// What [`Repository::status_scoped`] covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusScope<'a> {
    /// Every path. With `fsmonitor`, git uses its filesystem monitor and untracked cache and
    /// saves them in the index (which starts git's monitor daemon for the worktree).
    All {
        /// Use git's filesystem monitor and untracked cache.
        fsmonitor: bool,
    },
    /// These repository-relative paths; an empty list covers no path.
    Paths(&'a [String]),
    /// No path: only the branch header.
    Header,
}

/// What the index holds at a path (see [`Repository::index_entries`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexEntry {
    /// Stands for the mode, object and stage (all stages of a conflicted path together).
    pub fingerprint: u64,
    /// The path is a submodule.
    pub submodule: bool,
}

/// Which changes [`Repository::numstat_scoped`] counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountTarget {
    /// `HEAD` to worktree, staged and unstaged together (the empty tree before the first
    /// commit).
    Worktree,
    /// `HEAD` to index.
    Staged,
    /// Index to worktree.
    Unstaged,
}

/// Which pair of trees a diff compares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTarget {
    /// Index to worktree (unstaged changes).
    Unstaged,
    /// `HEAD` to index (staged changes).
    Staged,
    /// An untracked file against an empty file.
    Untracked,
    /// A commit against its first parent.
    Commit(String),
    /// Stash entry, by its commit, against its base; untracked files it holds included.
    Stash(String),
    /// Two revisions.
    Range {
        /// Old side.
        from: String,
        /// New side.
        to: String,
    },
}

/// Where a patch is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyTarget {
    /// The index only.
    Index,
    /// The worktree only.
    Worktree,
}

/// Commit options.
// Each flag maps to an independent git command-line option.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitOptions {
    /// Full message; the first line is the summary.
    pub message: String,
    /// Amend `HEAD` instead of creating a commit.
    pub amend: bool,
    /// Skip pre-commit and commit-msg hooks.
    pub no_verify: bool,
    /// Allow a commit without changes.
    pub allow_empty: bool,
    /// Keep the existing message when amending (ignores `message`).
    pub no_edit: bool,
}

/// Push options.
// Each flag maps to an independent git command-line option.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushOptions {
    /// Remote to push to; when absent git chooses it from its configuration.
    pub remote: Option<String>,
    /// Refspec or branch, defaulting to the current branch's push target. Set `remote` too:
    /// without it git reads this value as the remote.
    pub refspec: Option<String>,
    /// Use `--force-with-lease`.
    pub force_with_lease: bool,
    /// Use `--force`, which overrides `force_with_lease`.
    pub force: bool,
    /// Configure the pushed branch as upstream.
    pub set_upstream: bool,
    /// Push all tags too.
    ///
    /// Without `refspec`, git pushes only the tags and not the current branch.
    pub tags: bool,
}

/// Stash options.
// Each flag maps to an independent git command-line option.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StashOptions {
    /// Optional message.
    pub message: Option<String>,
    /// Include untracked files.
    pub include_untracked: bool,
    /// Stash only staged changes.
    pub staged: bool,
    /// Keep staged changes in the index.
    pub keep_index: bool,
    /// Limit to these paths.
    pub paths: Vec<String>,
}

/// Side to take when resolving a conflicted file.
///
/// In a rebase, ours is the branch rebased onto and theirs the commit being applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictSide {
    /// Our version.
    Ours,
    /// Their version.
    Theirs,
}

/// Log query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogQuery {
    /// Revision or range to list; defaults to `HEAD`.
    pub revision: Option<String>,
    /// Include all refs; `revision` is then ignored.
    pub all: bool,
    /// Maximum commits; 300 by default.
    pub limit: usize,
    /// Commits to skip.
    pub skip: usize,
    /// Restrict to commits touching this path.
    pub path: Option<String>,
    /// Commit message filter (`--grep`), a case-insensitive regular expression.
    pub grep: Option<String>,
    /// Author filter (`--author`), a regular expression; case-insensitive only when `grep` is
    /// set.
    pub author: Option<String>,
}

impl Default for LogQuery {
    fn default() -> Self {
        Self {
            revision: None,
            all: false,
            limit: 300,
            skip: 0,
            path: None,
            grep: None,
            author: None,
        }
    }
}

/// A discovered repository worktree.
///
/// Paths given to git commands are relative to the worktree root and matched literally: `*`, `?`,
/// `[` and a leading `:` are part of a name.
#[derive(Debug, Clone)]
pub struct Repository {
    runner: GitRunner,
    paths: RepoPaths,
}

impl Repository {
    /// Discover the repository containing the directory `path`.
    ///
    /// # Errors
    /// * [`GitError::NotARepository`] when git finds no worktree there, or refuses to use it (as
    ///   for unsafe ownership).
    /// * [`GitError::Io`] when git cannot be run in `path`, as when it is not a directory.
    pub fn discover(path: impl AsRef<Path>, log: CommandLog) -> Result<Self, GitError> {
        let path = path.as_ref();
        let probe = GitRunner::new(path, log.clone());
        let output = probe
            .read([
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--git-dir",
                "--git-common-dir",
            ])
            .map_err(|error| match error {
                GitError::Command { .. } => GitError::NotARepository(path.to_owned()),
                other => other,
            })?;
        let mut lines = output.lines();
        let (Some(root), Some(git_dir), Some(common_dir)) =
            (lines.next(), lines.next(), lines.next())
        else {
            return Err(GitError::NotARepository(path.to_owned()));
        };
        let root = PathBuf::from(root);
        Ok(Self {
            runner: GitRunner::new(&root, log),
            paths: RepoPaths {
                root,
                git_dir: PathBuf::from(git_dir),
                common_dir: PathBuf::from(common_dir),
            },
        })
    }

    /// This repository, run with a specific git executable.
    #[must_use]
    pub fn with_program(mut self, program: impl Into<OsString>) -> Self {
        self.runner = self.runner.with_program(program);
        self
    }

    /// Repository paths.
    #[must_use]
    pub const fn paths(&self) -> &RepoPaths {
        &self.paths
    }

    /// Worktree root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.paths.root
    }

    /// Underlying runner.
    #[must_use]
    pub const fn runner(&self) -> &GitRunner {
        &self.runner
    }

    /// Records retained in the command log, oldest first: mutating and explicitly logged
    /// commands, running or finished.
    #[must_use]
    pub fn command_log(&self) -> Vec<GitCommandRecord> {
        self.runner.log().records()
    }

    // ----- reads -----

    /// Where `HEAD` points.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn head(&self) -> Result<HeadState, GitError> {
        let symbolic = self
            .runner
            .run(&GitInvocation::read(["symbolic-ref", "--quiet", "HEAD"]));
        match symbolic {
            Ok(output) => {
                let reference = output.stdout_lossy();
                let reference = reference.trim();
                // Not `--short`, which gives `heads/x` when there is a tag `x`.
                let name = reference
                    .strip_prefix("refs/heads/")
                    .unwrap_or(reference)
                    .to_owned();
                let born = self
                    .runner
                    .run(&GitInvocation::read([
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        "HEAD",
                    ]))
                    .is_ok();
                Ok(if born {
                    HeadState::Branch { name }
                } else {
                    HeadState::Unborn { name }
                })
            }
            Err(GitError::Command { .. }) => Ok(HeadState::Detached {
                oid: self.runner.read(["rev-parse", "HEAD"])?.trim().to_owned(),
            }),
            Err(error) => Err(error),
        }
    }

    /// Multi-step operation in progress, from marker files in the git directory.
    #[must_use]
    pub fn operation(&self) -> RepoOperation {
        let git_dir = &self.paths.git_dir;
        let exists = |name: &str| git_dir.join(name).exists();
        if exists("rebase-merge") {
            RepoOperation::Rebasing
        } else if exists("rebase-apply") {
            if exists("rebase-apply/applying") {
                RepoOperation::ApplyingMailbox
            } else {
                RepoOperation::Rebasing
            }
        } else if exists("MERGE_HEAD") {
            RepoOperation::Merging
        } else if exists("CHERRY_PICK_HEAD") {
            RepoOperation::CherryPicking
        } else if exists("REVERT_HEAD") {
            RepoOperation::Reverting
        } else if exists("BISECT_LOG") || exists("BISECT_START") {
            // Each worktree bisects on its own.
            RepoOperation::Bisecting
        } else {
            RepoOperation::None
        }
    }

    /// Working tree status.
    ///
    /// # Errors
    /// * [`GitError`] when git fails or output is malformed.
    pub fn status(&self) -> Result<StatusSnapshot, GitError> {
        let output = self.runner.read([
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            "--find-renames",
        ])?;
        parse::parse_status(&output)
    }

    /// Working tree status limited to a scope.
    ///
    /// Paths are repository-relative and matched literally; a directory covers everything
    /// beneath it, and paths that no longer exist are fine. The branch header is always
    /// included.
    ///
    /// # Errors
    /// * [`GitError`] when git fails or output is malformed.
    pub fn status_scoped(&self, scope: StatusScope<'_>) -> Result<StatusSnapshot, GitError> {
        let mut args: Vec<&str> = Vec::new();
        let fsmonitor = matches!(scope, StatusScope::All { fsmonitor: true });
        if fsmonitor {
            args.extend([
                "-c",
                "core.fsmonitor=true",
                "-c",
                "core.untrackedCache=true",
            ]);
        }
        let paths: Option<Vec<&str>> = match scope {
            StatusScope::All { .. } => None,
            StatusScope::Paths(paths) if !paths.is_empty() => {
                Some(paths.iter().map(String::as_str).collect())
            }
            StatusScope::Paths(_) | StatusScope::Header => Some(HEADER_ONLY.to_vec()),
        };
        if paths.is_some() {
            args.push(LITERAL_PATHS);
        }
        args.extend([
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            "--find-renames",
        ]);
        if let Some(paths) = paths {
            args.push("--");
            args.extend(paths);
        }
        let mut invocation = GitInvocation::read(args);
        if fsmonitor {
            // The monitor's token and the untracked cache only help once saved in the index.
            invocation = invocation.env("GIT_OPTIONAL_LOCKS", "1");
        }
        parse::parse_status(&self.runner.run(&invocation)?.stdout_lossy())
    }

    /// Lines added and removed per (new) path for `target`, limited to `paths` when given
    /// (matched literally, directories covering everything beneath them; an empty list does not
    /// limit). Untracked files are not included; see [`Self::untracked_line_stats`].
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn numstat_scoped(
        &self,
        target: CountTarget,
        paths: Option<&[String]>,
    ) -> Result<BTreeMap<String, LineStats>, GitError> {
        let run = |base: Option<&str>| {
            let mut args = vec![LITERAL_PATHS, "diff", "--no-ext-diff", "--numstat", "-z"];
            match target {
                CountTarget::Unstaged => {}
                CountTarget::Staged => args.extend(["--cached", "--find-renames"]),
                CountTarget::Worktree => args.push("--find-renames"),
            }
            args.extend(base);
            if let Some(paths) = paths {
                args.push("--");
                args.extend(paths.iter().map(String::as_str));
            }
            self.runner.read(args)
        };
        let output = match target {
            CountTarget::Worktree => match run(Some("HEAD")) {
                Ok(output) => output,
                Err(error) => {
                    // No commits yet: compare against the empty tree of this object format.
                    let Ok(empty) = self.empty_tree() else {
                        return Err(error);
                    };
                    run(Some(&empty)).map_err(|_| error)?
                }
            },
            CountTarget::Staged | CountTarget::Unstaged => run(None)?,
        };
        Ok(parse::parse_numstat(&output))
    }

    /// Index entries by path, limited to `paths` when given (matched literally, directories
    /// covering everything beneath them; an empty list does not limit).
    /// Stat data is left out, so rewrites of the index that only refresh it change no
    /// fingerprint.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn index_entries(
        &self,
        paths: Option<&[String]>,
    ) -> Result<BTreeMap<String, IndexEntry>, GitError> {
        use std::hash::{Hash, Hasher};
        let mut args = vec![LITERAL_PATHS, "ls-files", "--stage", "-z"];
        if let Some(paths) = paths {
            args.push("--");
            args.extend(paths.iter().map(String::as_str));
        }
        let output = self.runner.read(args)?;
        let mut entries: BTreeMap<String, IndexEntry> = BTreeMap::new();
        for record in output.split('\0').filter(|record| !record.is_empty()) {
            let Some((entry, path)) = record.split_once('\t') else {
                continue;
            };
            let mut hasher = std::hash::DefaultHasher::new();
            entry.hash(&mut hasher);
            let known = entries.entry(path.to_owned()).or_default();
            known.fingerprint = known.fingerprint.rotate_left(17) ^ hasher.finish();
            known.submodule |= entry.starts_with("160000 ");
        }
        Ok(entries)
    }

    /// Paths in the index that git's ignore rules match, as after `git add -f`: git follows
    /// them all the same. With `submodule`, those in the index of the submodule checked out
    /// at that path, relative to it.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn ignored_index_paths(&self, submodule: Option<&str>) -> Result<Vec<String>, GitError> {
        let mut args = Vec::new();
        if let Some(submodule) = submodule {
            args.extend(["-C", submodule]);
        }
        args.extend([
            "ls-files",
            "--cached",
            "--ignored",
            "--exclude-standard",
            "-z",
        ]);
        let output = self.runner.read(args)?;
        Ok(output
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Paths whose content differs between two commits, both sides of renames included.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn paths_between(&self, from: &str, to: &str) -> Result<Vec<String>, GitError> {
        let output = self.runner.read([
            "diff-tree",
            "-r",
            "--name-only",
            "--no-renames",
            "--no-commit-id",
            "-z",
            from,
            to,
        ])?;
        Ok(output
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Diff for a target, optionally limited to paths (matched literally).
    ///
    /// Commits, stashes and ranges are shown through the `textconv` filters of the repository.
    /// Staged and unstaged changes are not: their lines can be staged, and the filter's output is
    /// not what the file holds.
    ///
    /// Output is decoded as lossy UTF-8, so a patch built from lines that are not UTF-8 fails to
    /// apply or writes replacement characters.
    ///
    /// # Errors
    /// * [`GitError`] when git fails or output is malformed.
    /// * [`GitError::Unsupported`] for [`DiffTarget::Untracked`] without exactly one path.
    pub fn diff(
        &self,
        target: &DiffTarget,
        paths: &[&str],
        context: u32,
    ) -> Result<Vec<DiffFile>, GitError> {
        let text_conv = match target {
            DiffTarget::Unstaged | DiffTarget::Staged | DiffTarget::Untracked => "--no-textconv",
            DiffTarget::Commit(_) | DiffTarget::Stash(_) | DiffTarget::Range { .. } => "--textconv",
        };
        self.diff_with(target, paths, context, text_conv)
    }

    /// Like [`Self::diff`], but always with the contents as stored, so that patches can be built
    /// from it.
    ///
    /// # Errors
    /// * As [`Self::diff`].
    pub fn diff_for_patch(
        &self,
        target: &DiffTarget,
        paths: &[&str],
        context: u32,
    ) -> Result<Vec<DiffFile>, GitError> {
        self.diff_with(target, paths, context, "--no-textconv")
    }

    fn diff_with(
        &self,
        target: &DiffTarget,
        paths: &[&str],
        context: u32,
        text_conv: &str,
    ) -> Result<Vec<DiffFile>, GitError> {
        let mut args: Vec<OsString> = vec![LITERAL_PATHS.into()];
        let context_arg = format!("-U{context}");
        match target {
            DiffTarget::Unstaged => {
                args.extend([
                    "diff".into(),
                    "--no-ext-diff".into(),
                    text_conv.into(),
                    context_arg.into(),
                ]);
            }
            DiffTarget::Staged => args.extend([
                "diff".into(),
                "--no-ext-diff".into(),
                text_conv.into(),
                "--cached".into(),
                "--find-renames".into(),
                context_arg.into(),
            ]),
            DiffTarget::Untracked => {
                let [path] = paths else {
                    return Err(GitError::Unsupported(
                        "untracked diffs require exactly one path".into(),
                    ));
                };
                let output = self.runner.run(&GitInvocation::read([
                    "diff",
                    "--no-ext-diff",
                    text_conv,
                    "--no-index",
                    &context_arg,
                    "--",
                    "/dev/null",
                    path,
                ]));
                // `--no-index` exits 1 when files differ.
                let text = match output {
                    Ok(output) => output.stdout_lossy(),
                    Err(GitError::Command {
                        code: Some(1),
                        stdout,
                        ..
                    }) => stdout + "\n",
                    Err(error) => return Err(error),
                };
                return parse_unified_diff(&text);
            }
            DiffTarget::Commit(oid) => args.extend([
                "show".into(),
                "--no-ext-diff".into(),
                text_conv.into(),
                "--format=".into(),
                "--find-renames".into(),
                "--first-parent".into(),
                "-m".into(),
                context_arg.into(),
                oid.into(),
            ]),
            DiffTarget::Stash(oid) => return self.stash_diff(oid, paths, context, text_conv),
            DiffTarget::Range { from, to } => args.extend([
                "diff".into(),
                "--no-ext-diff".into(),
                text_conv.into(),
                "--find-renames".into(),
                context_arg.into(),
                not_option(from)?.into(),
                not_option(to)?.into(),
            ]),
        }
        if !paths.is_empty() {
            args.push("--".into());
            args.extend(paths.iter().map(OsString::from));
        }
        let output = self.runner.read(args)?;
        parse_unified_diff(&output)
    }

    /// Diff of a stash. `git stash show` refuses paths, so the commits it is made of are
    /// compared instead: the first parent is its base, the third holds untracked files.
    fn stash_diff(
        &self,
        oid: &str,
        paths: &[&str],
        context: u32,
        text_conv: &str,
    ) -> Result<Vec<DiffFile>, GitError> {
        let range = |from: String, to: String| {
            self.diff_with(&DiffTarget::Range { from, to }, paths, context, text_conv)
        };
        let mut files = range(format!("{oid}^1"), oid.to_owned())?;
        if let Ok(untracked) = self.rev_parse(&format!("{oid}^3")) {
            files.extend(range(self.empty_tree()?, untracked)?);
        }
        Ok(files)
    }

    /// The empty tree of this repository's object format.
    fn empty_tree(&self) -> Result<String, GitError> {
        let output = self
            .runner
            .read(["hash-object", "-t", "tree", "/dev/null"])?;
        Ok(output.trim().to_owned())
    }

    /// Paths changed by a commit (against its first parent), a stash, a range, or the staged
    /// changes.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    /// * [`GitError::Unsupported`] for [`DiffTarget::Unstaged`] and [`DiffTarget::Untracked`].
    pub fn changed_files(&self, target: &DiffTarget) -> Result<Vec<ChangedFile>, GitError> {
        let output = match target {
            DiffTarget::Commit(oid) => self.runner.read([
                "show",
                "--format=",
                "--name-status",
                "-z",
                "--find-renames",
                "--first-parent",
                "-m",
                oid,
            ])?,
            DiffTarget::Stash(selector) => self.runner.read([
                "stash",
                "show",
                "--name-status",
                "-z",
                "--include-untracked",
                selector,
            ])?,
            DiffTarget::Range { from, to } => self.runner.read([
                "diff",
                "--name-status",
                "-z",
                "--find-renames",
                not_option(from)?,
                not_option(to)?,
            ])?,
            DiffTarget::Staged => {
                self.runner
                    .read(["diff", "--cached", "--name-status", "-z", "--find-renames"])?
            }
            DiffTarget::Unstaged | DiffTarget::Untracked => {
                return Err(GitError::Unsupported(
                    "use status for worktree changes".into(),
                ));
            }
        };
        Ok(parse::parse_name_status(&output))
    }

    /// Lines added and removed per (new) path for a target. Untracked files of the worktree are
    /// not included; see [`Self::untracked_line_stats`].
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    /// * [`GitError::Unsupported`] for [`DiffTarget::Untracked`].
    pub fn numstat(&self, target: &DiffTarget) -> Result<BTreeMap<String, LineStats>, GitError> {
        let output = match target {
            DiffTarget::Unstaged => {
                self.runner
                    .read(["diff", "--no-ext-diff", "--numstat", "-z"])?
            }
            DiffTarget::Staged => self.runner.read([
                "diff",
                "--no-ext-diff",
                "--cached",
                "--numstat",
                "-z",
                "--find-renames",
            ])?,
            DiffTarget::Commit(oid) => self.runner.read([
                "show",
                "--no-ext-diff",
                "--format=",
                "--numstat",
                "-z",
                "--find-renames",
                "--first-parent",
                "-m",
                oid,
            ])?,
            DiffTarget::Stash(selector) => self.runner.read([
                "stash",
                "show",
                "--no-ext-diff",
                "--numstat",
                "-z",
                "--include-untracked",
                selector,
            ])?,
            DiffTarget::Range { from, to } => self.runner.read([
                "diff",
                "--no-ext-diff",
                "--numstat",
                "-z",
                "--find-renames",
                not_option(from)?,
                not_option(to)?,
            ])?,
            DiffTarget::Untracked => {
                return Err(GitError::Unsupported(
                    "count untracked files with untracked_line_stats".into(),
                ));
            }
        };
        Ok(parse::parse_numstat(&output))
    }

    /// Lines added and removed per (new) path between `HEAD` and the worktree, staged and
    /// unstaged together. Before the first commit, against the empty tree. Untracked files
    /// are not included; see [`Self::untracked_line_stats`].
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn worktree_numstat(&self) -> Result<BTreeMap<String, LineStats>, GitError> {
        let against = |base: &str| {
            self.runner.read([
                "diff",
                "--no-ext-diff",
                "--numstat",
                "-z",
                "--find-renames",
                base,
            ])
        };
        let output = match against("HEAD") {
            Ok(output) => output,
            Err(error) => {
                // No commits yet: compare against the empty tree of this object format.
                let Ok(empty) = self.empty_tree() else {
                    return Err(error);
                };
                against(&empty).map_err(|_| error)?
            }
        };
        Ok(parse::parse_numstat(&output))
    }

    /// Lines of untracked files, counted as added, by path. Files larger than `max_bytes`,
    /// unreadable files, anything but regular files (symbolic links included), and paths beyond
    /// the first `max_files` are left out. A file with a NUL byte in its first 8000 bytes
    /// counts as binary, as git decides.
    #[must_use]
    pub fn untracked_line_stats<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p str>,
        max_files: usize,
        max_bytes: u64,
    ) -> BTreeMap<String, LineStats> {
        paths
            .into_iter()
            .take(max_files)
            .filter_map(|path| {
                let stats = count_lines(&self.root().join(path), max_bytes)?;
                Some((path.to_owned(), stats))
            })
            .collect()
    }

    /// Commits reachable from `HEAD` but not its upstream (unpushed commits). Empty when git
    /// cannot list them, as without an upstream.
    ///
    /// # Errors
    /// * [`GitError::Io`] when git cannot be run.
    pub fn unpushed(&self) -> Result<BTreeSet<String>, GitError> {
        match self.runner.read(["rev-list", "@{upstream}..HEAD"]) {
            Ok(output) => Ok(output.lines().map(str::to_owned).collect()),
            Err(GitError::Command { .. }) => Ok(BTreeSet::new()),
            Err(error) => Err(error),
        }
    }

    /// The branch others merge into: the remote's default branch (`origin/HEAD`), else a
    /// local `main` or `master`. `None` when there is none.
    ///
    /// # Errors
    /// * [`GitError::Io`] when git cannot be run.
    pub fn base_branch(&self) -> Result<Option<String>, GitError> {
        match self.runner.read([
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ]) {
            Ok(output) if !output.trim().is_empty() => return Ok(Some(output.trim().to_owned())),
            Ok(_) | Err(GitError::Command { .. }) => {}
            Err(error) => return Err(error),
        }
        for name in ["main", "master"] {
            let reference = format!("refs/heads/{name}");
            match self
                .runner
                .read(["rev-parse", "--verify", "--quiet", &reference])
            {
                Ok(_) => return Ok(Some(name.to_owned())),
                Err(GitError::Command { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// Local branches whose work is already in [`Self::base_branch`] (safe to delete). The
    /// base and its local counterpart are not included. Empty without a base branch.
    ///
    /// # Errors
    /// * [`GitError::Io`] when git cannot be run.
    pub fn merged_branches(&self) -> Result<BTreeSet<String>, GitError> {
        let Some(base) = self.base_branch()? else {
            return Ok(BTreeSet::new());
        };
        let local_base = base.split_once('/').map_or(base.as_str(), |(_, name)| name);
        let output = match self.runner.read([
            "for-each-ref",
            "--merged",
            &base,
            "--format=%(refname:lstrip=2)",
            "refs/heads",
        ]) {
            Ok(output) => output,
            Err(GitError::Command { .. }) => return Ok(BTreeSet::new()),
            Err(error) => return Err(error),
        };
        Ok(output
            .lines()
            .filter(|name| !name.is_empty() && *name != base && *name != local_base)
            .map(str::to_owned)
            .collect())
    }

    /// Check out one path as it was in a revision, overwriting it in the index and worktree.
    ///
    /// # Errors
    /// * [`GitError`] when the path does not exist in the revision or git fails.
    pub fn checkout_path(&self, revision: &str, path: &str) -> Result<(), GitError> {
        self.with_paths(&["checkout", not_option(revision)?], &[path])
    }

    /// Commit the staged changes into an older commit (`git commit --fixup` plus autosquash).
    /// Merge commits are kept, as in [`Self::autosquash`].
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when `oid` is not on the current branch, or merges cannot be
    ///   kept as they are. Whenever `HEAD` is left as it was, the changes are staged again.
    /// * [`GitError`] when the rebase stops or git fails.
    pub fn amend_into(&self, oid: &str) -> Result<(), GitError> {
        self.require_on_branch(oid)?;
        let before = self.rev_parse("HEAD")?;
        self.create_fixup(oid)?;
        let fixup = self.rev_parse("HEAD")?;
        let parent = format!("{oid}^");
        let result = self
            .rev_parse(&parent)
            .map_or_else(|_| self.autosquash("--root"), |base| self.autosquash(&base));
        if result.is_err()
            && self.operation() == RepoOperation::None
            && self.rev_parse("HEAD")? == fixup
        {
            self.reset(&before, ResetMode::Soft)?;
        }
        result
    }

    /// Stop unless `HEAD` is `oid`, the commit a choice was made from. Commits made since then
    /// would otherwise be rewritten, or leave the branch, unseen.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when `HEAD` is another commit.
    /// * [`GitError`] when git fails.
    pub fn expect_head(&self, oid: &str) -> Result<(), GitError> {
        if self.rev_parse("HEAD")? == oid {
            Ok(())
        } else {
            Err(head_moved())
        }
    }

    /// Number of merge commits reachable from `HEAD` but not `base` (from `HEAD` at all when
    /// `None`).
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn merges_since(&self, base: Option<&str>) -> Result<usize, GitError> {
        let range = since(base)?;
        let output = self.runner.read(["rev-list", "--merges", &range, "--"])?;
        Ok(output.lines().count())
    }

    fn require_on_branch(&self, oid: &str) -> Result<(), GitError> {
        match self
            .runner
            .read(["merge-base", "--is-ancestor", oid, "HEAD"])
        {
            Err(GitError::Command { code: Some(1), .. }) => Err(GitError::Unsupported(
                "The commit is no longer on the current branch; nothing was changed".into(),
            )),
            result => result.map(drop),
        }
    }

    /// Commit history. Empty for `HEAD` before the first commit.
    ///
    /// # Errors
    /// * [`GitError`] when the revision does not exist, git fails or output is malformed.
    pub fn log(&self, query: &LogQuery) -> Result<Vec<Commit>, GitError> {
        let mut args: Vec<String> = vec![
            "log".into(),
            parse::LOG_FORMAT.into(),
            format!("--max-count={}", query.limit),
            format!("--skip={}", query.skip),
            "--topo-order".into(),
        ];
        if let Some(grep) = &query.grep {
            args.push(format!("--grep={grep}"));
            args.push("--regexp-ignore-case".into());
        }
        if let Some(author) = &query.author {
            args.push(format!("--author={author}"));
        }
        // `HEAD` is left to git's default: only then does git tell a branch without commits from
        // one it cannot read.
        let revision = query
            .revision
            .as_deref()
            .filter(|revision| *revision != "HEAD");
        if query.all {
            args.push("--all".into());
        } else if let Some(revision) = revision {
            args.push(not_option(revision)?.to_owned());
        }
        if query.path.is_some() {
            args.insert(0, LITERAL_PATHS.into());
        }
        args.push("--".into());
        if let Some(path) = &query.path {
            args.push(path.clone());
        }
        match self.runner.read(&args) {
            Ok(output) => parse::parse_log(&output),
            // An unborn branch has no history.
            Err(GitError::Command { stderr, .. })
                if stderr.contains("does not have any commits") =>
            {
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        }
    }

    /// Full commit message.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn commit_message(&self, oid: &str) -> Result<String, GitError> {
        Ok(self
            .runner
            .read(["log", "-1", "--format=%B", oid])?
            .trim_end()
            .to_owned())
    }

    /// Commits reachable from `to` but not `from`, at most 10,000.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn commits_between(&self, from: &str, to: &str) -> Result<Vec<Commit>, GitError> {
        self.log(&LogQuery {
            revision: Some(format!("{from}..{to}")),
            limit: 10_000,
            ..LogQuery::default()
        })
    }

    /// Local branches, most recently committed first.
    ///
    /// # Errors
    /// * [`GitError`] when git fails or output is malformed.
    pub fn branches(&self) -> Result<Vec<Branch>, GitError> {
        let output = self.runner.read([
            "for-each-ref",
            "--sort=-committerdate",
            parse::BRANCH_FORMAT,
            "refs/heads",
        ])?;
        parse::parse_branches(&output, self.root())
    }

    /// Remote-tracking branches.
    ///
    /// # Errors
    /// * [`GitError`] when git fails or output is malformed.
    pub fn remote_branches(&self) -> Result<Vec<RemoteBranch>, GitError> {
        let output = self.runner.read([
            "for-each-ref",
            "--sort=refname",
            parse::REMOTE_BRANCH_FORMAT,
            "refs/remotes",
        ])?;
        parse::parse_remote_branches(&output, &self.remote_names()?)
    }

    fn remote_names(&self) -> Result<Vec<String>, GitError> {
        let output = self.runner.read(["remote"])?;
        Ok(output.lines().map(str::to_owned).collect())
    }

    /// Configured remotes.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn remotes(&self) -> Result<Vec<Remote>, GitError> {
        Ok(parse::parse_remotes(&self.runner.read(["remote", "-v"])?))
    }

    /// Tags, newest first.
    ///
    /// # Errors
    /// * [`GitError`] when git fails or output is malformed.
    pub fn tags(&self) -> Result<Vec<Tag>, GitError> {
        let output = self.runner.read([
            "for-each-ref",
            "--sort=-creatordate",
            parse::TAG_FORMAT,
            "refs/tags",
        ])?;
        parse::parse_tags(&output)
    }

    /// Stash entries.
    ///
    /// # Errors
    /// * [`GitError`] when git fails or output is malformed.
    pub fn stashes(&self) -> Result<Vec<StashEntry>, GitError> {
        let output = self.runner.read(["stash", "list", parse::STASH_FORMAT])?;
        parse::parse_stashes(&output)
    }

    /// `HEAD` reflog, newest first. Empty when the git command fails.
    ///
    /// # Errors
    /// * [`GitError::Io`] when git cannot be run.
    /// * [`GitError::Parse`] when output is malformed.
    pub fn reflog(&self, limit: usize) -> Result<Vec<ReflogEntry>, GitError> {
        let limit = format!("--max-count={limit}");
        match self
            .runner
            .read(["log", "-g", parse::REFLOG_FORMAT, &limit, "HEAD", "--"])
        {
            Ok(output) => parse::parse_reflog(&output),
            Err(GitError::Command { .. }) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// Worktrees of this repository.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn worktrees(&self) -> Result<Vec<Worktree>, GitError> {
        Ok(parse::parse_worktrees(&self.runner.read([
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ])?))
    }

    /// Submodules of this repository.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn submodules(&self) -> Result<Vec<Submodule>, GitError> {
        if !self.root().join(".gitmodules").exists() {
            return Ok(Vec::new());
        }
        let mut submodules = parse::parse_submodules(&self.runner.read(["submodule", "status"])?);
        // A line break in a submodule's path forges a line naming any directory, which may hold
        // files that git takes for a repository with its own configuration. Keep real ones.
        let index = self.runner.read(["ls-files", "--stage", "-z"])?;
        let paths: BTreeSet<&str> = index
            .split('\0')
            .filter_map(|entry| entry.strip_prefix("160000 ")?.split_once('\t'))
            .map(|(_, path)| path)
            .collect();
        submodules.retain(|submodule| paths.contains(submodule.path.as_str()));
        Ok(submodules)
    }

    /// File content at a revision (`HEAD:path`), the index (`:path`), or `None` when absent.
    ///
    /// # Errors
    /// * [`GitError::Io`] when git cannot be run.
    pub fn show_file(&self, spec: &str) -> Result<Option<Vec<u8>>, GitError> {
        match self.runner.run(&GitInvocation::read(["show", spec])) {
            Ok(output) => Ok(Some(output.stdout)),
            Err(GitError::Command { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Resolve a revision to a full object id.
    ///
    /// A full object id is returned as it is, even when no such object exists.
    ///
    /// # Errors
    /// * [`GitError`] when the revision does not exist or git fails.
    pub fn rev_parse(&self, revision: &str) -> Result<String, GitError> {
        Ok(self
            .runner
            .read(["rev-parse", "--verify", "--end-of-options", revision])?
            .trim()
            .to_owned())
    }

    /// Merge base of two revisions.
    ///
    /// # Errors
    /// * [`GitError`] when no merge base exists or git fails.
    pub fn merge_base(&self, left: &str, right: &str) -> Result<String, GitError> {
        Ok(self
            .runner
            .read(["merge-base", not_option(left)?, not_option(right)?])?
            .trim()
            .to_owned())
    }

    /// Read a configuration value.
    ///
    /// # Errors
    /// * [`GitError::Io`] when git cannot be run.
    pub fn config_get(&self, key: &str) -> Result<Option<String>, GitError> {
        match self.runner.read(["config", "--get", key]) {
            Ok(value) => Ok(Some(value.trim().to_owned())),
            Err(GitError::Command { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    // ----- index and worktree -----

    /// Stage paths (including deletions).
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn stage(&self, paths: &[&str]) -> Result<(), GitError> {
        self.with_paths(&["add", "--all"], paths)
    }

    /// Stage everything.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn stage_all(&self) -> Result<(), GitError> {
        self.runner.write(["add", "--all"]).map(drop)
    }

    /// Unstage paths, keeping worktree changes.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn unstage(&self, paths: &[&str]) -> Result<(), GitError> {
        if self.has_head() {
            self.with_paths(&["restore", "--staged"], paths)
        } else {
            self.with_paths(&["rm", "--cached", "--quiet", "-r"], paths)
        }
    }

    /// Unstage everything. During a merge, cherry-pick or revert, this also ends the operation,
    /// keeping the worktree.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn unstage_all(&self) -> Result<(), GitError> {
        if self.has_head() {
            self.runner.write(["reset", "--quiet"]).map(drop)
        } else {
            self.runner
                .write(["rm", "--cached", "--quiet", "-r", "."])
                .map(drop)
        }
    }

    /// Mark untracked paths as intent-to-add so their lines can be staged individually.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn intent_to_add(&self, paths: &[&str]) -> Result<(), GitError> {
        self.with_paths(&["add", "--intent-to-add"], paths)
    }

    /// Discard all changes to paths, matched literally: restore tracked paths from `HEAD`
    /// (deleting those it lacks) and delete untracked ones. Conflicted or staged-only paths are
    /// restored in both index and worktree. Before the first commit, tracked paths are only
    /// removed from the index; their files stay.
    ///
    /// # Errors
    /// * [`GitError`] when git fails or an untracked file cannot be removed.
    pub fn discard(&self, tracked: &[&str], untracked: &[&str]) -> Result<(), GitError> {
        if !tracked.is_empty() {
            if self.has_head() {
                self.with_paths(
                    &["restore", "--staged", "--worktree", "--source=HEAD"],
                    tracked,
                )?;
            } else {
                self.with_paths(&["rm", "--cached", "--quiet", "-r", "-f"], tracked)?;
            }
        }
        if !untracked.is_empty() {
            self.with_paths(&["clean", "-f", "-d", "-q"], untracked)?;
        }
        Ok(())
    }

    /// Discard only worktree changes, keeping staged content.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn discard_unstaged(&self, paths: &[&str]) -> Result<(), GitError> {
        self.with_paths(&["restore", "--worktree"], paths)
    }

    /// Apply a patch to the index or worktree. Its hunks need context, which git checks their
    /// place by; [`Self::stage_lines`] and its counterparts also take diffs without any.
    ///
    /// # Errors
    /// * [`GitError::Command`] when the patch does not apply cleanly.
    /// * [`GitError::Io`] when git cannot be run.
    pub fn apply_patch(
        &self,
        patch: &str,
        target: ApplyTarget,
        reverse: bool,
    ) -> Result<(), GitError> {
        self.apply(patch, target, reverse, false)
    }

    /// Apply a patch. `zero_context` takes the line numbers of hunks without context as they
    /// are; without it, git only puts such hunks at the start or end of a file.
    fn apply(
        &self,
        patch: &str,
        target: ApplyTarget,
        reverse: bool,
        zero_context: bool,
    ) -> Result<(), GitError> {
        let mut args = vec!["apply", "--whitespace=nowarn"];
        if zero_context {
            args.push("--unidiff-zero");
        }
        if target == ApplyTarget::Index {
            args.push("--cached");
        }
        if reverse {
            args.push("--reverse");
        }
        args.push("-");
        self.runner
            .run(&GitInvocation::write(args).stdin(patch.as_bytes()))
            .map(drop)
    }

    /// Stage selected lines of an unstaged diff.
    ///
    /// # Errors
    /// * [`GitError`] when the patch cannot be built or applied.
    pub fn stage_lines(
        &self,
        file: &DiffFile,
        selection: &BTreeSet<DiffLineId>,
    ) -> Result<(), GitError> {
        self.apply_selection(
            file,
            selection,
            PatchDirection::Forward,
            ApplyTarget::Index,
            false,
        )
    }

    /// Unstage selected lines of a staged diff.
    ///
    /// # Errors
    /// * [`GitError`] when the patch cannot be built or applied.
    pub fn unstage_lines(
        &self,
        file: &DiffFile,
        selection: &BTreeSet<DiffLineId>,
    ) -> Result<(), GitError> {
        self.apply_selection(
            file,
            selection,
            PatchDirection::Reverse,
            ApplyTarget::Index,
            true,
        )
    }

    /// Discard selected lines of an unstaged diff from the worktree.
    ///
    /// # Errors
    /// * [`GitError`] when the patch cannot be built or applied.
    pub fn discard_lines(
        &self,
        file: &DiffFile,
        selection: &BTreeSet<DiffLineId>,
    ) -> Result<(), GitError> {
        self.apply_selection(
            file,
            selection,
            PatchDirection::Reverse,
            ApplyTarget::Worktree,
            true,
        )
    }

    fn apply_selection(
        &self,
        file: &DiffFile,
        selection: &BTreeSet<DiffLineId>,
        direction: PatchDirection,
        target: ApplyTarget,
        reverse: bool,
    ) -> Result<(), GitError> {
        let Some(patch) = build_patch(file, selection, direction)? else {
            return Ok(());
        };
        let zero_context = !has_context(file);
        if zero_context {
            // Unstaging is the one selection made from the staged diff.
            let diff = if target == ApplyTarget::Index && reverse {
                DiffTarget::Staged
            } else {
                DiffTarget::Unstaged
            };
            self.require_unchanged(file, &diff)?;
        }
        self.apply(&patch, target, reverse, zero_context)
    }

    /// Stop unless `target` still compares the contents `file` was read from. Without context,
    /// git cannot notice that lines moved, and would change others that look the same.
    fn require_unchanged(&self, file: &DiffFile, target: &DiffTarget) -> Result<(), GitError> {
        let mut paths: Vec<&str> = [&file.old_path, &file.new_path]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        paths.dedup();
        // The header names both contents by their object ids.
        let current = self.diff(target, &paths, 0)?;
        if current.iter().any(|current| current.header == file.header) {
            Ok(())
        } else {
            Err(GitError::Unsupported(format!(
                "{} changed since it was last shown; nothing was changed. Look at the diff and \
                 try again",
                file.path()
            )))
        }
    }

    /// Resolve a conflicted path (matched literally) by taking one side, then stage it.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn resolve_conflict(&self, path: &str, side: ConflictSide) -> Result<(), GitError> {
        let flag = match side {
            ConflictSide::Ours => "--ours",
            ConflictSide::Theirs => "--theirs",
        };
        self.with_paths(&["checkout", flag], &[path])?;
        self.stage(&[path])
    }

    /// Append a pattern to the repository `.gitignore`.
    ///
    /// # Errors
    /// * [`GitError::Io`] when the file cannot be written.
    /// * [`GitError::Unsupported`] when it is a symbolic link, which git does not follow either.
    pub fn ignore(&self, pattern: &str) -> Result<(), GitError> {
        let path = self.root().join(".gitignore");
        // The repository's authors choose where a link points, which can be outside of it.
        if path.is_symlink() {
            return Err(GitError::Unsupported(
                ".gitignore is a symbolic link".into(),
            ));
        }
        Self::append_line(&path, pattern)
    }

    /// Append a pattern to `.git/info/exclude`.
    ///
    /// # Errors
    /// * [`GitError::Io`] when the file cannot be written.
    pub fn exclude(&self, pattern: &str) -> Result<(), GitError> {
        let info = self.paths.common_dir.join("info");
        std::fs::create_dir_all(&info)?;
        Self::append_line(&info.join("exclude"), pattern)
    }

    fn append_line(path: &Path, line: &str) -> Result<(), GitError> {
        use std::io::Write as _;
        let existing = std::fs::read(path).unwrap_or_default();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        if !existing.is_empty() && !existing.ends_with(b"\n") {
            file.write_all(b"\n")?;
        }
        writeln!(file, "{line}")?;
        Ok(())
    }

    /// Delete every untracked file and directory (ignored files stay).
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn clean_untracked(&self) -> Result<(), GitError> {
        self.runner.write(["clean", "-f", "-d"]).map(drop)
    }

    // ----- commits -----

    /// Create or amend a commit.
    ///
    /// # Errors
    /// * [`GitError`] when hooks reject the commit or git fails.
    pub fn commit(&self, options: &CommitOptions) -> Result<(), GitError> {
        let mut args = vec!["commit"];
        if options.amend {
            args.push("--amend");
        }
        if options.no_verify {
            args.push("--no-verify");
        }
        if options.allow_empty {
            args.push("--allow-empty");
        }
        let invocation = if options.no_edit {
            args.push("--no-edit");
            GitInvocation::write(args)
        } else {
            // The message is final text: lines starting with `#` are content, not comments.
            args.extend(["--cleanup=whitespace", "--file=-"]);
            GitInvocation::write(args).stdin(options.message.as_bytes())
        };
        self.runner.run(&invocation).map(drop)
    }

    /// Prefill text from a file-backed commit message source, or `None` when it is absent or
    /// blank. [`CommitMessageSource::Env`] belongs to the caller and always yields `None`.
    /// Anything but a regular file of at most 1 MiB is ignored, as is a
    /// [`CommitMessageSource::EditMsg`] that only repeats the message of `HEAD`.
    ///
    /// Drafts keep `#` lines (they are content); git-generated files and templates have
    /// comment lines stripped as `git commit` would.
    ///
    /// # Errors
    /// * [`GitError`] when git fails or a file cannot be read.
    pub fn commit_message_from(
        &self,
        source: CommitMessageSource,
    ) -> Result<Option<String>, GitError> {
        let Some(path) = self.commit_message_path(source)? else {
            return Ok(None);
        };
        let Some(raw) = read_message_file(&path)? else {
            return Ok(None);
        };
        let text = self.clean_message(&raw, !source.is_draft())?;
        if text.is_empty() {
            return Ok(None);
        }
        if source == CommitMessageSource::EditMsg && self.has_head() {
            // After a successful commit the file still holds that commit's message.
            let head = self.clean_message(&self.commit_message("HEAD")?, true)?;
            if head == text {
                return Ok(None);
            }
        }
        Ok(Some(text))
    }

    /// File holding a commit message source, whether or not it exists yet; `None` for the
    /// environment and for an unset `commit.template`.
    ///
    /// # Errors
    /// * [`GitError::Io`] when git cannot be run to read `commit.template`.
    pub fn commit_message_path(
        &self,
        source: CommitMessageSource,
    ) -> Result<Option<PathBuf>, GitError> {
        let git_dir = &self.paths.git_dir;
        Ok(Some(match source {
            CommitMessageSource::Env => return Ok(None),
            CommitMessageSource::BcodeDraft => git_dir.join(BCODE_COMMIT_DRAFT),
            CommitMessageSource::LazygitDraft => git_dir.join(LAZYGIT_COMMIT_DRAFT),
            CommitMessageSource::Merge => git_dir.join("MERGE_MSG"),
            CommitMessageSource::Squash => git_dir.join("SQUASH_MSG"),
            CommitMessageSource::EditMsg => git_dir.join("COMMIT_EDITMSG"),
            CommitMessageSource::Template => match self.config_path("commit.template")? {
                // Relative templates resolve against the worktree, as for `git commit`.
                Some(template) => self.paths.root.join(template),
                None => return Ok(None),
            },
        }))
    }

    /// Store an unsent commit message as bcode's draft; blank text removes the draft.
    ///
    /// # Errors
    /// * [`GitError`] when the file cannot be written or removed.
    pub fn save_commit_draft(&self, message: &str) -> Result<(), GitError> {
        let path = self.paths.git_dir.join(BCODE_COMMIT_DRAFT);
        if message.trim().is_empty() {
            return remove_if_present(&path);
        }
        // Write then rename, so readers never see a partial file.
        let partial = self
            .paths
            .git_dir
            .join(format!("{BCODE_COMMIT_DRAFT}.partial"));
        std::fs::write(&partial, message)?;
        std::fs::rename(&partial, &path)?;
        Ok(())
    }

    /// Remove the files of commit message sources a commit consumed, so their text is not
    /// offered again. [`CommitMessageSource::Env`] has no file, and
    /// [`CommitMessageSource::Template`] is never removed: a template is meant to be reused,
    /// and is often shared by every repository.
    ///
    /// # Errors
    /// * [`GitError`] when a file exists but cannot be removed.
    pub fn consume_commit_messages(&self, sources: &[CommitMessageSource]) -> Result<(), GitError> {
        for source in sources {
            if *source == CommitMessageSource::Template {
                continue;
            }
            if let Some(path) = self.commit_message_path(*source)? {
                remove_if_present(&path)?;
            }
        }
        Ok(())
    }

    fn clean_message(&self, raw: &str, strip_comments: bool) -> Result<String, GitError> {
        let args: &[&str] = if strip_comments {
            &["stripspace", "--strip-comments"]
        } else {
            &["stripspace"]
        };
        let output = self
            .runner
            .run(&GitInvocation::read(args.iter().copied()).stdin(raw.as_bytes()))?;
        Ok(output.stdout_lossy().trim_end().to_owned())
    }

    fn config_path(&self, key: &str) -> Result<Option<String>, GitError> {
        match self.runner.read(["config", "--path", "--get", key]) {
            Ok(value) if !value.trim().is_empty() => Ok(Some(value.trim().to_owned())),
            Ok(_) | Err(GitError::Command { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Reword `HEAD` or an older commit on the current branch. Rewording `HEAD` amends it, so
    /// staged changes go into the commit too. Pre-commit and commit-msg hooks are skipped.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when the commit is not on the current branch, or, for one older
    ///   than `HEAD`, when it or a later commit is a merge.
    /// * [`GitError`] when the rebase stops or git fails.
    pub fn reword(&self, oid: &str, message: &str) -> Result<(), GitError> {
        let head = self.rev_parse("HEAD")?;
        let target = self.rev_parse(oid)?;
        if head == target {
            return self.commit(&CommitOptions {
                message: message.to_owned(),
                amend: true,
                no_verify: true,
                allow_empty: true,
                no_edit: false,
            });
        }
        self.require_on_branch(&target)?;
        let message_file = self.paths.git_dir.join("BCODE_REWORD_MSG");
        std::fs::write(&message_file, message)?;
        let quoted = shell_quote(&message_file.to_string_lossy());
        let parent = format!("{target}^");
        let base = self.rev_parse(&parent).ok();
        let result = self.rewrite_todo(
            base.as_deref(),
            &[(
                target.clone(),
                vec![
                    format!("pick {target}"),
                    format!("exec git commit --amend --no-verify --allow-empty --cleanup=whitespace --file={quoted}"),
                ],
            )],
        );
        let _ = std::fs::remove_file(&message_file);
        result
    }

    /// Revert commits.
    ///
    /// # Errors
    /// * [`GitError`] when the revert conflicts or git fails.
    pub fn revert(&self, oids: &[&str]) -> Result<(), GitError> {
        let mut args = vec!["revert", "--no-edit"];
        if oids.iter().any(|oid| self.is_merge(oid)) {
            args.extend(["-m", "1"]);
        }
        args.extend(oids);
        self.runner.write(args).map(drop)
    }

    /// Cherry-pick commits in order.
    ///
    /// # Errors
    /// * [`GitError`] when the pick conflicts or git fails.
    pub fn cherry_pick(&self, oids: &[&str]) -> Result<(), GitError> {
        let mut args = vec!["cherry-pick", "--allow-empty"];
        args.extend(oids);
        self.runner.write(args).map(drop)
    }

    /// Reset `HEAD`.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn reset(&self, target: &str, mode: ResetMode) -> Result<(), GitError> {
        self.runner
            .write(["reset", mode.flag(), not_option(target)?])
            .map(drop)
    }

    /// Create a `fixup!` commit for `oid` from the staged changes.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn create_fixup(&self, oid: &str) -> Result<(), GitError> {
        let fixup = format!("--fixup={oid}");
        self.runner.write(["commit", &fixup]).map(drop)
    }

    // ----- rebase -----

    /// Run an interactive rebase onto `base` with a prepared todo list (oldest first). A `None`
    /// base rewrites from the root commit.
    ///
    /// No editor is opened, so [`RebaseAction::Reword`](bcode_git_models::RebaseAction::Reword)
    /// keeps the message and `Squash` keeps git's combined one. `Edit` stops the rebase and
    /// returns `Ok`.
    ///
    /// The list names every commit after `base`, dropped ones included, so that a commit made
    /// after the list was prepared cannot fall off the branch.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when the list does not name exactly the commits after `base`,
    ///   or one of them is a merge; nothing is changed.
    /// * [`GitError`] when the rebase stops on a conflict or git fails.
    pub fn rebase_interactive(
        &self,
        base: Option<&str>,
        todo: &[RebaseTodoItem],
    ) -> Result<(), GitError> {
        let output = self.runner.read(["rev-list", &since(base)?, "--"])?;
        let current: BTreeSet<&str> = output.lines().collect();
        if current != todo.iter().map(|item| item.oid.as_str()).collect() {
            return Err(head_moved());
        }
        let lines: Vec<String> = todo
            .iter()
            .map(|item| format!("{} {}", item.action.keyword(), item.oid))
            .collect();
        self.run_rebase_todo(base, &lines.join("\n"), &[])
    }

    /// Rebase with `--autosquash` onto `base` (`--root` for all history), applying pending
    /// fixups. Merge commits are made again, so they stay in the history.
    ///
    /// Folding fixups leaves the files of `HEAD` as they were. When they come out different,
    /// making a merge again lost changes that only the merge had, and `HEAD` is put back.
    ///
    /// Uncommitted changes to tracked files are stashed meanwhile. When a rebase across merges
    /// stops, they stay in the stash list, and the error says so.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when merges cannot be kept as they are; `HEAD` is unchanged.
    /// * [`GitError`] when the rebase stops or git fails.
    pub fn autosquash(&self, base: &str) -> Result<(), GitError> {
        let before = self.rev_parse("HEAD")?;
        // `HEAD:` names the tree of `HEAD`.
        let tree = self.rev_parse("HEAD:")?;
        let merges = self.merges_since((base != "--root").then_some(base))? > 0;
        let rebase = |mode| {
            self.runner
                .write(["rebase", "--interactive", "--autosquash", mode, base])
                .map(drop)
        };
        if !merges {
            return rebase("--autostash");
        }
        // Not left to `--autostash`: it puts the changes back before the result can be checked,
        // and where they conflict with it, `HEAD` could not be put back any more.
        let stash = self.stash_all("Before autosquash")?;
        let mut result = rebase("--rebase-merges");
        if result.is_ok() && self.rev_parse("HEAD:")? != tree {
            result = self.reset(&before, ResetMode::Keep).and_then(|()| {
                Err(GitError::Unsupported(
                    "A merge commit holds changes of its own that rewriting would lose; \
                     history was left as it was"
                        .into(),
                ))
            });
        }
        let Some(stash) = stash else {
            return result;
        };
        if self.operation() == RepoOperation::None {
            return self.stash_apply(&stash, true).and(result);
        }
        result.map_err(|error| stash_waits(error, &stash))
    }

    /// Stash every change to tracked files; `None` when there are none.
    fn stash_all(&self, message: &str) -> Result<Option<StashEntry>, GitError> {
        let top = || self.stashes().map(|stashes| stashes.into_iter().next());
        let before = top()?.map(|entry| entry.oid);
        self.stash_push(&StashOptions {
            message: Some(message.to_owned()),
            ..StashOptions::default()
        })?;
        Ok(top()?.filter(|entry| Some(&entry.oid) != before.as_ref()))
    }

    /// Rebase the current branch onto `upstream`. `keep_merges` makes its merge commits again;
    /// otherwise it flattens them. Neither depends on `rebase.rebaseMerges`.
    ///
    /// # Errors
    /// * [`GitError`] when the rebase stops or git fails.
    pub fn rebase(&self, upstream: &str, keep_merges: bool) -> Result<(), GitError> {
        let merges = if keep_merges {
            "--rebase-merges"
        } else {
            "--no-rebase-merges"
        };
        let args = ["rebase", "--autostash", merges, not_option(upstream)?];
        self.runner.write(args).map(drop)
    }

    /// Continue the in-progress rebase, merge, cherry-pick, revert or mailbox application.
    ///
    /// # Errors
    /// * [`GitError`] when the operation stops again or git fails.
    /// * [`GitError::Unsupported`] when there is nothing to continue, also while bisecting.
    pub fn continue_operation(&self) -> Result<(), GitError> {
        let command = match self.operation() {
            RepoOperation::Rebasing => vec!["rebase", "--continue"],
            // Not `commit --no-edit`, which keeps git's comments in the message.
            RepoOperation::Merging => vec!["merge", "--continue"],
            RepoOperation::CherryPicking => vec!["cherry-pick", "--continue"],
            RepoOperation::Reverting => vec!["revert", "--continue"],
            RepoOperation::ApplyingMailbox => vec!["am", "--continue"],
            RepoOperation::Bisecting | RepoOperation::None => {
                return Err(GitError::Unsupported("nothing to continue".into()));
            }
        };
        self.runner.write(command).map(drop)
    }

    /// Abort the in-progress operation.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    /// * [`GitError::Unsupported`] when there is nothing to abort.
    pub fn abort_operation(&self) -> Result<(), GitError> {
        let command = match self.operation() {
            RepoOperation::Rebasing => vec!["rebase", "--abort"],
            RepoOperation::Merging => vec!["merge", "--abort"],
            RepoOperation::CherryPicking => vec!["cherry-pick", "--abort"],
            RepoOperation::Reverting => vec!["revert", "--abort"],
            RepoOperation::ApplyingMailbox => vec!["am", "--abort"],
            RepoOperation::Bisecting => vec!["bisect", "reset"],
            RepoOperation::None => {
                return Err(GitError::Unsupported("nothing to abort".into()));
            }
        };
        self.runner.write(command).map(drop)
    }

    /// Skip the current commit of the in-progress rebase, cherry-pick or revert.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    /// * [`GitError::Unsupported`] when none of these is in progress.
    pub fn skip_operation(&self) -> Result<(), GitError> {
        let command = match self.operation() {
            RepoOperation::Rebasing => vec!["rebase", "--skip"],
            RepoOperation::CherryPicking => vec!["cherry-pick", "--skip"],
            RepoOperation::Reverting => vec!["revert", "--skip"],
            _ => return Err(GitError::Unsupported("nothing to skip".into())),
        };
        self.runner.write(command).map(drop)
    }

    /// Rewrite the todo list of an interactive rebase from `base`, replacing the `pick` line of
    /// each listed commit with the given lines and keeping others.
    fn rewrite_todo(
        &self,
        base: Option<&str>,
        replacements: &[(String, Vec<String>)],
    ) -> Result<(), GitError> {
        let commits = match base {
            Some(base) => self.commits_between(base, "HEAD")?,
            None => self.log(&LogQuery {
                limit: 100_000,
                ..LogQuery::default()
            })?,
        };
        let mut lines = Vec::new();
        for commit in commits.iter().rev() {
            if let Some((_, replacement)) = replacements.iter().find(|(oid, _)| *oid == commit.oid)
            {
                lines.extend(replacement.iter().cloned());
            } else {
                lines.push(format!("pick {}", commit.oid));
            }
        }
        self.run_rebase_todo(base, &lines.join("\n"), &[])
    }

    fn run_rebase_todo(
        &self,
        base: Option<&str>,
        todo: &str,
        extra: &[&str],
    ) -> Result<(), GitError> {
        if self.merges_since(base)? > 0 {
            return Err(GitError::Unsupported(
                "Rewriting across merge commits is not supported".into(),
            ));
        }
        let todo_file = self.paths.git_dir.join("BCODE_REBASE_TODO");
        std::fs::write(&todo_file, format!("{todo}\n"))?;
        let editor = format!("cp {}", shell_quote(&todo_file.to_string_lossy()));
        let mut args = vec!["rebase", "--interactive", "--autostash", "--keep-empty"];
        args.extend(extra);
        args.push(base.unwrap_or("--root"));
        let result = self
            .runner
            .run(&GitInvocation::write(args).env("GIT_SEQUENCE_EDITOR", editor));
        let _ = std::fs::remove_file(&todo_file);
        result.map(drop)
    }

    // ----- branches -----

    /// Check out a branch, tag or commit. As in git, the name of a branch that exists on one
    /// remote only creates the local branch tracking it. `target` is never read as a path.
    ///
    /// # Errors
    /// * [`GitError`] when `target` names none of these, local changes would be overwritten or
    ///   git fails.
    pub fn checkout(&self, target: &str) -> Result<(), GitError> {
        self.runner
            .write(["checkout", not_option(target)?, "--"])
            .map(drop)
    }

    /// Check out a remote branch as a new tracking local branch.
    ///
    /// # Errors
    /// * [`GitError`] when the local branch exists or git fails.
    pub fn checkout_remote_branch(&self, remote_branch: &RemoteBranch) -> Result<(), GitError> {
        let full = remote_branch.full_name();
        self.runner
            .write(["checkout", "--track", "-b", &remote_branch.name, &full])
            .map(drop)
    }

    /// Create a branch at `start` (default `HEAD`), optionally checking it out.
    ///
    /// # Errors
    /// * [`GitError`] when the name is invalid or exists, or git fails.
    pub fn create_branch(
        &self,
        name: &str,
        start: Option<&str>,
        checkout: bool,
    ) -> Result<(), GitError> {
        let mut args = if checkout {
            vec!["checkout", "-b", name]
        } else {
            vec!["branch", name]
        };
        args.extend(start.map(not_option).transpose()?);
        self.runner.write(args).map(drop)
    }

    /// Rename a branch.
    ///
    /// # Errors
    /// * [`GitError`] when the new name is invalid or exists, or git fails.
    pub fn rename_branch(&self, old: &str, new: &str) -> Result<(), GitError> {
        self.runner.write(["branch", "-m", old, new]).map(drop)
    }

    /// Delete a local branch.
    ///
    /// # Errors
    /// * [`GitError`] when the branch is unmerged and `force` is false, or git fails.
    pub fn delete_branch(&self, name: &str, force: bool) -> Result<(), GitError> {
        let flag = if force { "-D" } else { "-d" };
        self.runner.write(["branch", flag, name]).map(drop)
    }

    /// Delete a branch on a remote. A tag of the same name there stays.
    ///
    /// # Errors
    /// * [`GitError`] when the push fails.
    pub fn delete_remote_branch(&self, remote: &str, name: &str) -> Result<(), GitError> {
        let reference = format!("refs/heads/{}", not_option(name)?);
        self.runner
            .write(["push", remote, "--delete", &reference])
            .map(drop)
    }

    /// Merge `target` into the current branch. With `squash`, the result is only staged, not
    /// committed.
    ///
    /// # Errors
    /// * [`GitError`] when the merge conflicts, both `squash` and `no_ff` are set, or git fails.
    pub fn merge(&self, target: &str, squash: bool, no_ff: bool) -> Result<(), GitError> {
        let mut args = vec!["merge", "--no-edit"];
        if squash {
            args.push("--squash");
        }
        if no_ff {
            args.push("--no-ff");
        }
        args.push(not_option(target)?);
        self.runner.write(args).map(drop)
    }

    /// Set or unset the upstream of a branch.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn set_upstream(&self, branch: &str, upstream: Option<&str>) -> Result<(), GitError> {
        upstream
            .map_or_else(
                || self.runner.write(["branch", "--unset-upstream", branch]),
                |upstream| {
                    let flag = format!("--set-upstream-to={upstream}");
                    self.runner.write(["branch", &flag, branch])
                },
            )
            .map(drop)
    }

    /// Fast-forward a local branch to its upstream, fetching the upstream first.
    ///
    /// A branch checked out here or in another worktree is merged (fast-forward only) in
    /// that worktree, so its files move with it; any other branch only has its ref moved.
    ///
    /// # Errors
    /// * [`GitError`] when the fetch fails, the branch has diverged from its upstream or its
    ///   worktree's changes are in the way.
    /// * [`GitError::Unsupported`] when the branch has no upstream or it is no branch of a remote.
    pub fn fast_forward(&self, branch: &Branch) -> Result<(), GitError> {
        let upstream = branch
            .upstream
            .as_deref()
            .ok_or_else(|| GitError::Unsupported(format!("{} has no upstream", branch.name)))?;
        let followed = branch.upstream_branch.as_ref().ok_or_else(|| {
            GitError::Unsupported(format!("the upstream {upstream} is no branch of a remote"))
        })?;
        // The full name, as the remote may have a tag of the same name.
        let remote_ref = format!("refs/heads/{}", not_option(&followed.name)?);
        self.runner
            .write(["fetch", not_option(&followed.remote)?, &remote_ref])?;
        if branch.is_head {
            return self
                .runner
                .write(["merge", "--ff-only", upstream])
                .map(drop);
        }
        let checked_out = self
            .worktrees()?
            .into_iter()
            .find(|worktree| worktree.branch.as_deref() == Some(branch.name.as_str()));
        if let Some(worktree) = checked_out {
            return self
                .runner
                .write([
                    OsStr::new("-C"),
                    worktree.path.as_os_str(),
                    OsStr::new("merge"),
                    OsStr::new("--ff-only"),
                    OsStr::new(upstream),
                ])
                .map(drop);
        }
        // Not checked out anywhere: a local fetch moves the ref, refusing anything but a
        // fast-forward.
        let refspec = format!("refs/remotes/{upstream}:refs/heads/{}", branch.name);
        self.runner
            .write(["fetch", "--quiet", ".", &refspec])
            .map(drop)
    }

    // ----- remotes -----

    /// Fetch from one remote or all remotes, pruning deleted branches.
    ///
    /// # Errors
    /// * [`GitError`] when the fetch fails.
    pub fn fetch(&self, remote: Option<&str>) -> Result<(), GitError> {
        let mut args = vec!["fetch", "--prune"];
        match remote {
            Some(remote) => args.push(remote),
            None => args.push("--all"),
        }
        self.runner.write(args).map(drop)
    }

    /// Pull the current branch from its upstream. `rebase` forces rebasing or merging; `None`
    /// leaves the choice to git's configuration.
    ///
    /// # Errors
    /// * [`GitError`] when the pull fails or conflicts.
    pub fn pull(&self, rebase: Option<bool>) -> Result<(), GitError> {
        let mut args = vec!["pull", "--no-edit"];
        match rebase {
            Some(true) => args.push("--rebase"),
            Some(false) => args.push("--no-rebase"),
            None => {}
        }
        self.runner.write(args).map(drop)
    }

    /// Number of merge commits not in the upstream that [`Self::pull`] with `rebase` would
    /// flatten. It follows git's configuration: `branch.<name>.rebase`, then `pull.rebase`, and
    /// `rebase.rebaseMerges`. Zero without an upstream, since nothing can be pulled then.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn pull_flattens(&self, rebase: Option<bool>) -> Result<usize, GitError> {
        let configured = |key: &str| {
            self.config_get(key)
                .map(|value| value.map(|value| value.to_ascii_lowercase()))
        };
        let off = |value: &str| matches!(value, "false" | "no" | "off" | "0");
        let mut mode = rebase.map(|rebase| rebase.to_string());
        if mode.is_none()
            && let HeadState::Branch { name } = self.head()?
        {
            mode = configured(&format!("branch.{name}.rebase"))?;
        }
        if mode.is_none() {
            mode = configured("pull.rebase")?;
        }
        let rebases =
            mode.is_some_and(|mode| !off(&mode) && !matches!(mode.as_str(), "merges" | "m"));
        if !rebases
            || configured("rebase.rebaseMerges")?.is_some_and(|value| !off(&value))
            || self.rev_parse("@{upstream}").is_err()
        {
            return Ok(0);
        }
        self.merges_since(Some("@{upstream}"))
    }

    /// Push.
    ///
    /// # Errors
    /// * [`GitError`] when the push is rejected or fails.
    pub fn push(&self, options: &PushOptions) -> Result<(), GitError> {
        let mut args = vec!["push".to_owned()];
        if options.force_with_lease {
            args.push("--force-with-lease".into());
        }
        if options.force {
            args.push("--force".into());
        }
        if options.set_upstream {
            args.push("--set-upstream".into());
        }
        if options.tags {
            args.push("--tags".into());
        }
        args.extend(options.remote.clone());
        args.extend(options.refspec.clone());
        self.runner.write(args).map(drop)
    }

    /// Add a remote.
    ///
    /// # Errors
    /// * [`GitError`] when the name exists or is invalid, or git fails.
    pub fn add_remote(&self, name: &str, url: &str) -> Result<(), GitError> {
        self.runner.write(["remote", "add", name, url]).map(drop)
    }

    /// Remove a remote.
    ///
    /// # Errors
    /// * [`GitError`] when the remote does not exist or git fails.
    pub fn remove_remote(&self, name: &str) -> Result<(), GitError> {
        self.runner.write(["remote", "remove", name]).map(drop)
    }

    /// Rename a remote.
    ///
    /// # Errors
    /// * [`GitError`] when the remote does not exist, the name is taken, or git fails.
    pub fn rename_remote(&self, old: &str, new: &str) -> Result<(), GitError> {
        self.runner.write(["remote", "rename", old, new]).map(drop)
    }

    /// Change a remote URL.
    ///
    /// # Errors
    /// * [`GitError`] when the remote does not exist or git fails.
    pub fn set_remote_url(&self, name: &str, url: &str) -> Result<(), GitError> {
        self.runner
            .write(["remote", "set-url", name, url])
            .map(drop)
    }

    // ----- tags -----

    /// Create a lightweight or annotated tag; it is annotated when `message` is given. The
    /// message is kept as it is, except that its last line is ended. `tag.gpgSign` signs annotated
    /// tags only.
    ///
    /// # Errors
    /// * [`GitError`] when the tag exists, the name is invalid, or git fails.
    pub fn create_tag(
        &self,
        name: &str,
        target: &str,
        message: Option<&str>,
    ) -> Result<(), GitError> {
        let target = not_option(target)?;
        let invocation = message.map_or_else(
            // Only an annotated tag can be signed, so git would ask for a message.
            || GitInvocation::write(["tag", "--no-sign", name, target]),
            |message| {
                // A signature follows the message and must start on a line of its own.
                let end = if message.ends_with('\n') { "" } else { "\n" };
                GitInvocation::write([
                    "tag",
                    "--annotate",
                    "--cleanup=verbatim",
                    "--file=-",
                    name,
                    target,
                ])
                .stdin(format!("{message}{end}"))
            },
        );
        self.runner.run(&invocation).map(drop)
    }

    /// Delete a local tag.
    ///
    /// # Errors
    /// * [`GitError`] when the tag does not exist or git fails.
    pub fn delete_tag(&self, name: &str) -> Result<(), GitError> {
        self.runner.write(["tag", "--delete", name]).map(drop)
    }

    /// Push a tag to a remote.
    ///
    /// # Errors
    /// * [`GitError`] when the push fails.
    pub fn push_tag(&self, remote: &str, name: &str) -> Result<(), GitError> {
        let refspec = format!("refs/tags/{name}");
        self.runner.write(["push", remote, &refspec]).map(drop)
    }

    // ----- stash -----

    /// Stash changes. Succeeds without creating an entry when there are no changes.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn stash_push(&self, options: &StashOptions) -> Result<(), GitError> {
        let mut args = vec!["stash".to_owned(), "push".to_owned()];
        if options.include_untracked {
            args.push("--include-untracked".into());
        }
        if options.staged {
            args.push("--staged".into());
        }
        if options.keep_index {
            args.push("--keep-index".into());
        }
        if let Some(message) = &options.message {
            args.push(format!("--message={message}"));
        }
        if !options.paths.is_empty() {
            // Only with paths: without any, git itself uses a pattern to find untracked files.
            args.insert(0, LITERAL_PATHS.into());
            args.push("--".into());
            args.extend(options.paths.iter().cloned());
        }
        self.runner.write(args).map(drop)
    }

    /// The selector (`stash@{n}`) of `entry`, once the list is known to still hold its commit
    /// there. Selectors move whenever the list changes, so they never choose a stash alone.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when the list changed since `entry` was read.
    /// * [`GitError::Io`] when git cannot be run.
    pub fn stash_selector(&self, entry: &StashEntry) -> Result<String, GitError> {
        let selector = entry.selector();
        match self.rev_parse(&selector) {
            Ok(oid) if oid == entry.oid => Ok(selector),
            Ok(_) | Err(GitError::Command { .. }) => Err(GitError::Unsupported(format!(
                "The stash list changed: \"{}\" is no longer {selector}. Look at the list and \
                 try again",
                entry.message
            ))),
            Err(error) => Err(error),
        }
    }

    /// Apply a stash, optionally dropping it once it is applied completely.
    ///
    /// When only its staged state no longer fits, the changes are applied unstaged. A stash to
    /// be dropped is then kept, since it still holds what was staged.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when the stash list changed (see [`Self::stash_selector`]),
    ///   or a stash to be dropped was applied without its staged state.
    /// * [`GitError`] when the stash conflicts or git fails; the stash is kept.
    pub fn stash_apply(&self, entry: &StashEntry, pop: bool) -> Result<(), GitError> {
        self.stash_selector(entry)?;
        match self.runner.write(["stash", "apply", "--index", &entry.oid]) {
            Ok(_) if pop => self.stash_drop(entry),
            Ok(_) => Ok(()),
            // Git changed nothing yet: it could not stage what the stash had staged.
            Err(GitError::Command { stderr, .. }) if stderr.contains("Try without --index") => {
                self.runner
                    .write(["stash", "apply", &entry.oid])
                    .map_err(stash_conflict)?;
                if pop {
                    return Err(GitError::Unsupported(
                        "Applied, but what the stash had staged could not be staged again, so \
                         the stash is kept"
                            .into(),
                    ));
                }
                Ok(())
            }
            Err(error) => Err(stash_conflict(error)),
        }
    }

    /// Drop a stash.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when the stash list changed (see [`Self::stash_selector`]).
    /// * [`GitError`] when git fails.
    pub fn stash_drop(&self, entry: &StashEntry) -> Result<(), GitError> {
        let selector = self.stash_selector(entry)?;
        self.runner.write(["stash", "drop", &selector]).map(drop)
    }

    /// Rename a stash entry, which moves it to the top of the stash list.
    ///
    /// It is stored under its new name before the old entry is dropped. Git does not store the
    /// commit that is already on top again, so the renamed entry is a new commit with the same
    /// content.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when the stash list changed (see [`Self::stash_selector`]).
    /// * [`GitError`] when git fails. The stash is then listed under its old name, its new one
    ///   or both.
    pub fn stash_rename(&self, entry: &StashEntry, message: &str) -> Result<(), GitError> {
        self.stash_selector(entry)?;
        if entry.message == message {
            return Ok(());
        }
        let mut commit = self
            .runner
            .run(&GitInvocation::read(["cat-file", "commit", &entry.oid]))?
            .stdout;
        let headers = commit
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .ok_or_else(|| GitError::Parse(format!("invalid stash commit {}", entry.oid)))?;
        commit.truncate(headers + 2);
        commit.extend_from_slice(message.as_bytes());
        commit.push(b'\n');
        let renamed = self
            .runner
            .run(
                &GitInvocation::write(["hash-object", "-t", "commit", "-w", "--stdin"])
                    .stdin(commit),
            )?
            .stdout_lossy();
        let message = format!("--message={message}");
        self.runner
            .write(["stash", "store", &message, renamed.trim()])?;
        self.stash_drop(&StashEntry {
            index: entry.index + 1,
            ..entry.clone()
        })
    }

    /// Create a branch from a stash entry, at the commit it was made on, and drop the entry.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when the stash list changed (see [`Self::stash_selector`]).
    /// * [`GitError`] when the branch exists, the stash conflicts, or git fails; the stash is
    ///   kept.
    pub fn stash_branch(&self, name: &str, entry: &StashEntry) -> Result<(), GitError> {
        self.stash_selector(entry)?;
        self.runner
            .write(["stash", "branch", name, &entry.oid])
            .map_err(stash_conflict)?;
        self.stash_drop(entry)
    }

    // ----- bisect -----

    /// Start bisecting between a bad and a good revision.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn bisect_start(&self, bad: &str, good: &str) -> Result<(), GitError> {
        self.runner.write(["bisect", "start", bad, good]).map(drop)
    }

    /// Mark a revision during bisect (`good`, `bad` or `skip`).
    ///
    /// # Errors
    /// * [`GitError`] when not bisecting or git fails.
    pub fn bisect_mark(&self, term: &str, revision: &str) -> Result<String, GitError> {
        self.runner.write(["bisect", term, revision])
    }

    /// End bisecting.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn bisect_reset(&self) -> Result<(), GitError> {
        self.runner.write(["bisect", "reset"]).map(drop)
    }

    // ----- worktrees and submodules -----

    /// Add a worktree for a new or existing branch. `start` is where a new branch (`create`)
    /// begins; it is ignored for an existing one.
    ///
    /// # Errors
    /// * [`GitError`] when the path exists or git fails.
    pub fn add_worktree(
        &self,
        path: &Path,
        branch: &str,
        create: bool,
        start: Option<&str>,
    ) -> Result<(), GitError> {
        let path = path.to_string_lossy();
        let mut args = vec!["worktree", "add"];
        if create {
            args.extend(["-b", branch, &path]);
            args.extend(start);
        } else {
            args.extend([&path, branch]);
        }
        self.runner.write(args).map(drop)
    }

    /// Ignored files in the worktree at `path`, relative to it, files before directories. A
    /// directory with nothing but ignored files is one entry ending in `/`. Empty when the
    /// worktree's directory is gone.
    ///
    /// `path` must be absolute: a relative one can wrongly count as gone.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn ignored_files(&self, path: &Path) -> Result<Vec<String>, GitError> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let output = self.runner.read([
            OsStr::new("-C"),
            path.as_os_str(),
            OsStr::new("status"),
            OsStr::new("--porcelain=v2"),
            OsStr::new("-z"),
            OsStr::new("--ignored"),
            OsStr::new("--untracked-files=normal"),
        ])?;
        let mut ignored: Vec<String> = output
            .split('\0')
            .filter_map(|record| record.strip_prefix("! "))
            .map(str::to_owned)
            .collect();
        ignored.sort_by_key(|name| name.ends_with('/'));
        Ok(ignored)
    }

    /// Remove a worktree. Git deletes its ignored files without a word, so the removal stops
    /// unless `ignored` names them all (see [`Self::ignored_files`]).
    ///
    /// `path` must be absolute: with a relative one, ignored files can be deleted unchecked.
    ///
    /// # Errors
    /// * [`GitError::Unsupported`] when an ignored file not in `ignored` would be deleted.
    /// * [`GitError`] when the worktree is dirty and `force` is false, or git fails.
    pub fn remove_worktree(
        &self,
        path: &Path,
        force: bool,
        ignored: &[String],
    ) -> Result<(), GitError> {
        let mut unnamed = self.ignored_files(path)?;
        unnamed.retain(|name| !ignored.contains(name));
        if !unnamed.is_empty() {
            return Err(GitError::Unsupported(format!(
                "Not removed: ignored files would be deleted: {}",
                unnamed.join(", ")
            )));
        }
        let path = path.to_string_lossy();
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.push(&path);
        self.runner.write(args).map(drop)
    }

    /// Initialize and update submodules recursively.
    ///
    /// # Errors
    /// * [`GitError`] when git fails.
    pub fn update_submodules(&self) -> Result<(), GitError> {
        self.runner
            .write(["submodule", "update", "--init", "--recursive"])
            .map(drop)
    }

    // ----- helpers -----

    fn has_head(&self) -> bool {
        self.runner
            .run(&GitInvocation::read([
                "rev-parse",
                "--verify",
                "--quiet",
                "HEAD",
            ]))
            .is_ok()
    }

    fn is_merge(&self, oid: &str) -> bool {
        let parent = format!("{oid}^2");
        self.runner
            .run(&GitInvocation::read([
                "rev-parse",
                "--verify",
                "--quiet",
                &parent,
            ]))
            .is_ok()
    }

    fn with_paths(&self, command: &[&str], paths: &[&str]) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut args: Vec<&str> = vec![LITERAL_PATHS];
        args.extend(command);
        args.push("--");
        args.extend(paths);
        self.runner.write(args).map(drop)
    }
}

/// The commits of `HEAD` that `base` lacks, as a revision range.
fn since(base: Option<&str>) -> Result<String, GitError> {
    base.map_or_else(
        || Ok("HEAD".to_owned()),
        |base| Ok(format!("{}..HEAD", not_option(base)?)),
    )
}

/// Whether `file` was read with context: a hunk starts or ends with an unchanged line. One that
/// replaces a whole file has none with any setting. Unchanged lines between changes say nothing,
/// as `diff.interHunkContext` joins hunks without context too.
fn has_context(file: &DiffFile) -> bool {
    file.hunks
        .iter()
        .flat_map(|hunk| [hunk.lines.first(), hunk.lines.last()])
        .flatten()
        .any(|line| line.kind == DiffLineKind::Context)
}

fn head_moved() -> GitError {
    GitError::Unsupported(
        "HEAD moved since it was last shown; nothing was changed. Look at the commits and try \
         again"
            .into(),
    )
}

/// Say where the uncommitted changes are while an operation waits to be continued.
fn stash_waits(error: GitError, stash: &StashEntry) -> GitError {
    match error {
        GitError::Command {
            args,
            code,
            stdout,
            stderr,
        } => GitError::Command {
            args,
            code,
            stdout,
            stderr: format!(
                "{}\nYour uncommitted changes are in the stash \"{}\": pop it when the rebase is \
                 done.",
                stderr.trim_end(),
                stash.message
            ),
        },
        other => other,
    }
}

/// Say what conflicts: git reports a stash's conflicts on standard output, behind a message
/// that does not mention them.
fn stash_conflict(error: GitError) -> GitError {
    match error {
        GitError::Command {
            args, code, stdout, ..
        } if stdout.contains("CONFLICT") => GitError::Command {
            stderr: stdout
                .lines()
                .filter(|line| line.starts_with("CONFLICT"))
                .chain(["The stash is kept until you drop it."])
                .collect::<Vec<_>>()
                .join("\n"),
            args,
            code,
            stdout,
        },
        other => other,
    }
}

/// `name`, unless git would read it as an option. A remote can hold refs with such names, and
/// options such as `--output=<file>` and `--exec=<command>` write files and run commands.
/// `-`, the previous branch, is fine.
fn not_option(name: &str) -> Result<&str, GitError> {
    if name.starts_with('-') && name != "-" {
        return Err(GitError::Unsupported(format!(
            "git would read the name {name} as an option"
        )));
    }
    Ok(name)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// bcode's draft commit message, in the (per-worktree) git directory.
pub const BCODE_COMMIT_DRAFT: &str = "BCODE_GIT_COMMIT_MSG";
/// lazygit's unsent commit message, in the git directory.
pub const LAZYGIT_COMMIT_DRAFT: &str = "LAZYGIT_PENDING_COMMIT";
/// Larger files are not messages; they are ignored rather than loaded.
const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

fn read_message_file(path: &Path) -> Result<Option<String>, GitError> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_MESSAGE_BYTES => {
            let bytes = std::fs::read(path)?;
            Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn remove_if_present(path: &Path) -> Result<(), GitError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Lines of a file as an addition, or `None` when it is unreadable, not a regular file, or
/// larger than `max_bytes`.
fn count_lines(path: &Path, max_bytes: u64) -> Option<LineStats> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes[..bytes.len().min(8000)].contains(&0) {
        return Some(LineStats::binary());
    }
    // Pieces between newlines, less the empty one after a final newline (or of an empty file).
    let pieces = bytes.split(|byte| *byte == b'\n').count();
    let lines = pieces - usize::from(bytes.is_empty() || bytes.ends_with(b"\n"));
    Some(LineStats::text(u64::try_from(lines).unwrap_or(u64::MAX), 0))
}
