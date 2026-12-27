#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! GitHub review publisher plugin for Bcode.
//!
//! Serves three interfaces as thin adapters over `bcode_code_review_github`, which the review
//! itself links and calls in-process: the review publisher (`review-publisher/v1`, which
//! submits through the provider's `review-submit`), the read-only review importer
//! (`review-importer/v1`, which reads the provider's `pulls-activity`), and
//! the review-source provider (`review-source/v1`) itself.

use bcode_code_review_github::{
    GitHubReviewSource, repository_of_url, review_draft, same_repository,
};
use bcode_code_review_models::{
    DraftAnchor, ExternalAnchorMappingStatus, ExternalPublishReviewRequest,
    ExternalReviewAnchorMapping, ExternalReviewComment, ExternalReviewIdentity,
    ExternalReviewImportRequest, ExternalReviewImportResponse, ExternalReviewThread,
    ExternalReviewThreadState, PublishReviewPreviewResponse, PublishReviewResponse, PullLocator,
    RemoteAnchor, RemoteThread, ReviewAnchorKind, ReviewBundle, ReviewImporterManifest,
    ReviewPublisherCapabilities, ReviewPublisherManifest, ReviewSourcePullsActivityRequest,
    ReviewSubmitRequest, ReviewVerdict,
};
use bcode_code_review_models::{
    review_importer_contract, review_publisher_contract, review_source_contract,
};
use bcode_code_review_provider::{ProviderCallError, ReviewSourceProvider};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::env;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use thiserror::Error;

const PUBLISHER_ID: &str = "github_pr_review";
const DEFAULT_SUBMIT_EVENT: &str = "COMMENT";

/// GitHub review publisher plugin.
#[derive(Default)]
pub struct GitHubReviewPublisherPlugin;

impl Plugin for GitHubReviewPublisherPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn review_source_contract::v1::ReviewSource>()
            .provide::<dyn review_publisher_contract::v1::ReviewPublisher>()
            .provide::<dyn review_importer_contract::v1::ReviewImporter>();
    }
}

bcode_code_review_provider::review_source_provider!(GitHubReviewPublisherPlugin, |_plugin| {
    GitHubReviewSource
});

/// `review-publisher/v1`: submits through the provider's `review-submit`.
///
/// Option values are strings, such as `"123"` or `"false"`; `pull_request` is also taken as a
/// number, and `publish_when_moved` and the `fallback_*` options as booleans. A `repository`
/// other than the reviewed or checked out one needs a `pull_request`. A value of any other type
/// is refused before anything is sent. An absent or empty option means its default.
///
/// With `fallback_file_comments_to_summary` off, `preview` still succeeds for file or context
/// comments that make `submit` fail.
impl review_publisher_contract::v1::ReviewPublisher for GitHubReviewPublisherPlugin {
    fn manifest(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ReviewPublisherManifest>> + Send {
        std::future::ready(Ok(github_manifest()))
    }

    fn preview(
        &self,
        _cx: &Call,
        request: ExternalPublishReviewRequest,
    ) -> impl Future<Output = author::Result<PublishReviewPreviewResponse>> + Send {
        std::future::ready(
            preview_for_request(&request).map_err(|error| {
                author::Error::service("github_preview_failed", error.to_string())
            }),
        )
    }

    fn submit(
        &self,
        _cx: &Call,
        request: ExternalPublishReviewRequest,
    ) -> impl Future<Output = author::Result<PublishReviewResponse>> + Send {
        std::future::ready(
            submit_for_request(&request)
                .map_err(|error| author::Error::service("github_submit_failed", error.to_string())),
        )
    }
}

/// `review-importer/v1`: reads the provider's `pulls-activity`, read-only.
///
/// `pull_request` is a string or a number, and `repository` a string; other types are refused.
impl review_importer_contract::v1::ReviewImporter for GitHubReviewPublisherPlugin {
    fn manifest(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ReviewImporterManifest>> + Send {
        std::future::ready(Ok(github_importer_manifest()))
    }

    fn import_review(
        &self,
        _cx: &Call,
        request: ExternalReviewImportRequest,
    ) -> impl Future<Output = author::Result<ExternalReviewImportResponse>> + Send {
        std::future::ready(
            import_for_request(&request)
                .map_err(|error| author::Error::service("github_import_failed", error.to_string())),
        )
    }
}

fn github_importer_manifest() -> ReviewImporterManifest {
    ReviewImporterManifest {
        id: PUBLISHER_ID.to_string(),
        label: "GitHub PR review".to_string(),
        description: "Import existing GitHub pull request review threads read-only".to_string(),
        options_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "repository": { "type": "string", "description": "GitHub repository, owner/repo. Defaults to gh repo view, then origin remote." },
                "pull_request": { "type": "string", "description": "Pull request number, as a text or a number. Defaults to gh pr view, then branch patterns like pr/123." }
            }
        }),
    }
}

fn import_for_request(
    request: &ExternalReviewImportRequest,
) -> Result<ExternalReviewImportResponse, GitHubPublisherError> {
    let options = GitHubPublishOptions::for_import(
        &request.options,
        std::path::Path::new(&request.repo_root),
        request.pull_request.as_ref(),
    )?;
    let repository = options.resolve_repository()?;
    let number = options.resolve_pull_request(&repository)?;
    let activity = GitHubReviewSource.get_activity(&ReviewSourcePullsActivityRequest {
        repo_path: request.repo_root.clone(),
        repository: Some(repository.value),
        numbers: vec![number.value],
    })?;
    let threads = activity
        .activities
        .into_iter()
        .find(|activity| activity.number == number.value)
        .ok_or(GitHubPublisherError::MissingPullRequest)?
        .threads;
    Ok(import_threads(request, &threads))
}

/// GitHub's threads as imported threads, mapped onto the request's files.
fn import_threads(
    request: &ExternalReviewImportRequest,
    threads: &[RemoteThread],
) -> ExternalReviewImportResponse {
    let mut warnings = Vec::new();
    let threads = threads
        .iter()
        .map(|thread| {
            let mut mapping = map_anchor(request, &thread.anchor);
            if thread.outdated && mapping.status == ExternalAnchorMappingStatus::Exact {
                mapping.status = ExternalAnchorMappingStatus::Approximate;
                mapping.message = Some(
                    "GitHub marks this thread outdated; the anchor matches historical coordinates"
                        .to_string(),
                );
            }
            if mapping.status == ExternalAnchorMappingStatus::Unmappable {
                warnings.push(format!(
                    "GitHub thread {} at {} could not be mapped to the current review",
                    thread.id, thread.anchor.path
                ));
            }
            let state = if thread.outdated || thread.anchor.line.is_none() {
                ExternalReviewThreadState::Outdated
            } else if thread.resolved {
                ExternalReviewThreadState::Resolved
            } else {
                ExternalReviewThreadState::Open
            };
            ExternalReviewThread {
                identity: github_identity(
                    "thread",
                    &thread.id,
                    thread
                        .comments
                        .first()
                        .and_then(|comment| comment.url.clone()),
                ),
                state,
                mapping,
                comments: thread
                    .comments
                    .iter()
                    .map(|comment| ExternalReviewComment {
                        identity: github_identity("comment", &comment.id, comment.url.clone()),
                        author: Some(github_identity(
                            "user",
                            &comment.author.login,
                            comment.author.url.clone(),
                        )),
                        author_label: Some(comment.author.login.clone()),
                        body: comment.body.clone(),
                        created_at_ms: comment.created_at_ms,
                        updated_at_ms: comment.updated_at_ms,
                    })
                    .collect(),
            }
        })
        .collect();
    ExternalReviewImportResponse {
        importer_id: PUBLISHER_ID.to_string(),
        threads,
        warnings,
    }
}

fn github_identity(kind: &str, id: &str, url: Option<String>) -> ExternalReviewIdentity {
    ExternalReviewIdentity {
        provider_id: bcode_code_review_github::PROVIDER_ID.to_string(),
        external_id: format!("{kind}:{id}"),
        url,
    }
}

/// Map a thread's anchor onto the one line of the request's files it names.
fn map_anchor(
    request: &ExternalReviewImportRequest,
    anchor: &RemoteAnchor,
) -> ExternalReviewAnchorMapping {
    let unmappable = |message: &str| ExternalReviewAnchorMapping {
        status: ExternalAnchorMappingStatus::Unmappable,
        anchor: None,
        message: Some(message.to_string()),
    };
    let Some(file) = request
        .files
        .iter()
        .find(|file| file.display_path() == anchor.path)
    else {
        return unmappable("file is not present in the current review");
    };
    // Where GitHub places it now, else where it was written (an outdated thread).
    let Some(line) = anchor.line.or(anchor.original_line) else {
        return unmappable("GitHub marks this diff position as outdated");
    };
    let old_side = anchor.side == bcode_code_review_models::DiffSide::Old;
    let matching: Vec<_> = file
        .hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .filter(|candidate| {
            if old_side {
                candidate.old_line == Some(line)
            } else {
                candidate.new_line == Some(line)
            }
        })
        .collect();
    let [only] = matching.as_slice() else {
        return unmappable("diff line is absent or ambiguous in the current review");
    };
    let start = anchor
        .start_line
        .or(anchor.original_start_line)
        .or(Some(line));
    let start_old = anchor.start_side.map_or(old_side, |side| {
        side == bcode_code_review_models::DiffSide::Old
    });
    let (old_line, new_line) = if old_side {
        (Some(line), None)
    } else {
        (None, Some(line))
    };
    let (old_start, new_start) = if start_old {
        (start, None)
    } else {
        (None, start)
    };
    ExternalReviewAnchorMapping {
        status: ExternalAnchorMappingStatus::Exact,
        anchor: Some(DraftAnchor {
            kind: ReviewAnchorKind::Range,
            file_path: anchor.path.clone(),
            diff_row: 0,
            start_diff_row: None,
            end_diff_row: None,
            old_start,
            old_end: old_line,
            new_start,
            new_end: new_line,
            old_line,
            new_line,
            line_kind: only.kind,
            is_file_anchor: false,
            surface_id: None,
            source_id: None,
            group: None,
            head_oid: None,
            blob_oid: None,
            other_blob_oid: None,
            reply_to: None,
        }),
        message: None,
    }
}

fn github_manifest() -> ReviewPublisherManifest {
    ReviewPublisherManifest {
        pull_request_provider: Some(bcode_code_review_github::PROVIDER_ID.to_string()),
        id: PUBLISHER_ID.to_string(),
        label: "GitHub PR review".to_string(),
        description: "Publish review comments to a GitHub pull request".to_string(),
        capabilities: ReviewPublisherCapabilities {
            preview: true,
            submit: true,
            update_existing: false,
            supports_threads: true,
            supports_ranges: true,
            supports_inline_comments: true,
            supports_summary_comment: true,
        },
        options_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "repository": { "type": "string", "description": "GitHub repository, owner/repo. Defaults to gh repo view, then origin remote." },
                "pull_request": { "type": "string", "description": "Pull request number, as a text or a number. Defaults to gh pr view, then branch patterns like pr/123." },
                "submit_event": { "type": "string", "description": "GitHub review event", "default": "COMMENT", "enum": ["COMMENT", "REQUEST_CHANGES", "APPROVE"] },
                "summary": { "type": "string", "description": "Optional review summary body" },
                "fallback_file_comments_to_summary": { "type": "boolean", "description": "Summarize file/context comments instead of failing inline submit", "default": true },
                "fallback_unmapped_to_summary": { "type": "boolean", "description": "Include unmappable inline comments in the review summary instead of failing submit", "default": false },
                "publish_when_moved": { "type": "boolean", "description": "Publish for the reviewed commit even when the pull request has moved past it, instead of failing submit", "default": false }
            }
        }),
        route: None,
    }
}

/// The provider request publishing `bundle` with `options` to `repository`'s pull request
/// `number`.
fn submit_request(
    options: &GitHubPublishOptions,
    bundle: &ReviewBundle,
    repository: &str,
    number: u64,
) -> ReviewSubmitRequest {
    let verdict = options.verdict();
    let mut body = options.summary.clone().unwrap_or_default();
    // A comment-only review needs a body when it has nothing else.
    if body.is_empty() && verdict != ReviewVerdict::Approve {
        body = "Bcode review".to_string();
    }
    ReviewSubmitRequest {
        pull: PullLocator {
            repo_path: std::path::PathBuf::from(&bundle.repo_root)
                .display()
                .to_string(),
            repository: Some(repository.to_string()),
            number,
        },
        verdict,
        body,
        head_oid: bundle.head_oid.clone(),
        moved_head_accepted: options.publish_when_moved,
        bundle: Some(bundle.clone()),
        replies: Vec::new(),
        unplaced_into_body: options.fallback_unmapped_to_summary,
    }
}

fn preview_for_request(
    request: &ExternalPublishReviewRequest,
) -> Result<PublishReviewPreviewResponse, GitHubPublisherError> {
    let options = GitHubPublishOptions::for_publish(request)?;
    let repository = options.resolve_repository()?;
    let pull_request = options.resolve_pull_request(&repository)?;
    let draft = review_draft(&request.bundle);
    let provider = GitHubReviewSource.preview_review(&submit_request(
        &options,
        &request.bundle,
        &repository.value,
        pull_request.value,
    ))?;
    let mut output = String::new();
    output.push_str("# GitHub PR review preview\n\n");
    let _ = writeln!(
        output,
        "* Repository: `{}` ({})",
        repository.value, repository.source
    );
    let _ = writeln!(
        output,
        "* Pull request: `#{}` ({})",
        pull_request.value, pull_request.source
    );
    let _ = writeln!(output, "* Auth: {}", options.auth_source_for_preview());
    let _ = writeln!(output, "* Event: `{}`", options.submit_event);
    let _ = writeln!(output, "* Inline comments: `{}`", draft.inline.len());
    let _ = write!(
        output,
        "* Repository comments in summary: `{}`\n\n",
        draft.summarized.len()
    );
    if !draft.unplaced.is_empty() || draft.skipped_resolved > 0 {
        output.push_str("## Warnings\n\n");
        for unplaced in &draft.unplaced {
            let _ = writeln!(output, "* not on a diff line: {unplaced}");
        }
        if draft.skipped_resolved > 0 {
            let _ = writeln!(
                output,
                "* skipped {} resolved Bcode review thread{}",
                draft.skipped_resolved,
                if draft.skipped_resolved == 1 { "" } else { "s" }
            );
        }
        output.push('\n');
    }
    output.push_str(&provider.preview);
    Ok(PublishReviewPreviewResponse {
        publisher_id: PUBLISHER_ID.to_string(),
        preview: output,
    })
}

fn submit_for_request(
    request: &ExternalPublishReviewRequest,
) -> Result<PublishReviewResponse, GitHubPublisherError> {
    let options = GitHubPublishOptions::for_publish(request)?;
    let repository = options.resolve_repository()?;
    let pull_request = options.resolve_pull_request(&repository)?;
    let draft = review_draft(&request.bundle);
    if !draft.summarized.is_empty() && !options.fallback_file_comments_to_summary {
        return Err(GitHubPublisherError::UnmappableComments(
            draft
                .summarized
                .into_iter()
                .map(|comment| comment.text)
                .collect(),
        ));
    }
    let response = GitHubReviewSource
        .submit_review(&submit_request(
            &options,
            &request.bundle,
            &repository.value,
            pull_request.value,
        ))
        .map_err(|mut error| {
            if error.code == bcode_code_review_models::REVIEW_SOURCE_ERROR_STALE
                && !options.publish_when_moved
            {
                error
                    .message
                    .push_str(" (publish_when_moved publishes for the reviewed commit)");
            }
            error
        })?;
    Ok(PublishReviewResponse {
        publisher_id: PUBLISHER_ID.to_string(),
        submitted: true,
        output: response.url,
        message: format!(
            "published {} review comments to GitHub PR #{}",
            draft.inline.len(),
            pull_request.value
        ),
    })
}

/// Repository and pull request from the options, else from the request's pull request target
/// when it belongs to this provider. Options always win, so one that cannot be read is an error:
/// falling back would name another pull request.
///
/// A number belongs to its repository: when the options name another repository than the target's,
/// they must name the pull request too.
fn target_options(
    value: &serde_json::Value,
    target: Option<&bcode_code_review_models::ReviewPullRequestTarget>,
) -> Result<(Option<String>, Option<u64>), GitHubPublisherError> {
    let target = target.filter(|target| target.provider == bcode_code_review_github::PROVIDER_ID);
    if !value.is_null() && !value.is_object() {
        return Err(GitHubPublisherError::InvalidOption(
            "options must be an object".to_string(),
        ));
    }
    let repository = string_option(value, "repository")?
        .or_else(|| target.map(|target| target.repository.clone()));
    if repository
        .as_ref()
        .is_some_and(|repository| !repository.contains('/'))
    {
        return Err(GitHubPublisherError::InvalidOption(
            "repository must be owner/repo".to_string(),
        ));
    }
    let pull_request = match (pull_request_option(value)?, target, &repository) {
        (Some(number), _, _) => Some(number),
        (None, Some(target), Some(repository)) => {
            if !same_repository(repository, &target.repository) {
                return Err(GitHubPublisherError::UnnamedPullRequest(repository.clone()));
            }
            Some(target.number)
        }
        (None, _, _) => None,
    };
    Ok((repository, pull_request))
}

#[derive(Debug, Clone)]
struct GitHubPublishOptions {
    repository: Option<String>,
    pull_request: Option<u64>,
    repo_root: std::path::PathBuf,
    submit_event: String,
    summary: Option<String>,
    fallback_file_comments_to_summary: bool,
    fallback_unmapped_to_summary: bool,
    publish_when_moved: bool,
}

impl GitHubPublishOptions {
    /// The options of `request`, with what the reviewer accepted when asked.
    fn for_publish(request: &ExternalPublishReviewRequest) -> Result<Self, GitHubPublisherError> {
        let mut options = Self::from_json(&request.options, &request.bundle)?;
        options.publish_when_moved |= request.moved_head_accepted;
        Ok(options)
    }

    fn from_json(
        value: &serde_json::Value,
        bundle: &ReviewBundle,
    ) -> Result<Self, GitHubPublisherError> {
        let mut options = Self::for_import(
            value,
            std::path::Path::new(&bundle.repo_root),
            bundle.pull_request.as_ref(),
        )?;
        let submit_event = string_option(value, "submit_event")?
            .unwrap_or_else(|| DEFAULT_SUBMIT_EVENT.to_string())
            .to_uppercase();
        if !matches!(
            submit_event.as_str(),
            "COMMENT" | "REQUEST_CHANGES" | "APPROVE"
        ) {
            return Err(GitHubPublisherError::InvalidOption(
                "submit_event must be COMMENT, REQUEST_CHANGES, or APPROVE".to_string(),
            ));
        }
        options.submit_event = submit_event;
        options.summary = string_option(value, "summary")?;
        options.fallback_file_comments_to_summary =
            bool_option(value, "fallback_file_comments_to_summary")?.unwrap_or(true);
        options.fallback_unmapped_to_summary =
            bool_option(value, "fallback_unmapped_to_summary")?.unwrap_or(false);
        options.publish_when_moved = bool_option(value, "publish_when_moved")?.unwrap_or(false);
        Ok(options)
    }

    /// The options an import reads (the target only).
    fn for_import(
        value: &serde_json::Value,
        repo_root: &Path,
        target: Option<&bcode_code_review_models::ReviewPullRequestTarget>,
    ) -> Result<Self, GitHubPublisherError> {
        let (repository, pull_request) = target_options(value, target)?;
        Ok(Self {
            repository,
            pull_request,
            repo_root: repo_root.to_path_buf(),
            submit_event: DEFAULT_SUBMIT_EVENT.to_string(),
            summary: None,
            fallback_file_comments_to_summary: true,
            fallback_unmapped_to_summary: false,
            publish_when_moved: false,
        })
    }

    /// The neutral verdict of the GitHub event the options name.
    fn verdict(&self) -> ReviewVerdict {
        match self.submit_event.as_str() {
            "APPROVE" => ReviewVerdict::Approve,
            "REQUEST_CHANGES" => ReviewVerdict::RequestChanges,
            _ => ReviewVerdict::Comment,
        }
    }

    fn resolve_repository(&self) -> Result<ResolvedValue<String>, GitHubPublisherError> {
        if let Some(repository) = &self.repository {
            return Ok(ResolvedValue::new(repository.clone(), "options"));
        }
        self.checkout_repository()
    }

    /// The repository of the local checkout.
    fn checkout_repository(&self) -> Result<ResolvedValue<String>, GitHubPublisherError> {
        // The address, since a name alone does not tell GitHub Enterprise from github.com.
        if let Some(repository) = gh_output(
            &["repo", "view", "--json", "url", "-q", ".url"],
            &self.repo_root,
        )
        .ok()
        .and_then(|url| repository_of_url(&url))
        {
            return Ok(ResolvedValue::new(repository, "gh repo view"));
        }
        let remote = command_output("git", &["remote", "get-url", "origin"], &self.repo_root)?;
        parse_github_remote_url(&remote)
            .map(|repository| ResolvedValue::new(repository, "origin remote"))
            .ok_or(GitHubPublisherError::MissingRepository)
    }

    /// The pull request in `repository` (from [`Self::resolve_repository`]): the one named, else
    /// the local checkout's when it is a checkout of `repository`.
    fn resolve_pull_request(
        &self,
        repository: &ResolvedValue<String>,
    ) -> Result<ResolvedValue<u64>, GitHubPublisherError> {
        if let Some(pull_request) = self.pull_request {
            return Ok(ResolvedValue::new(pull_request, "options"));
        }
        // A repository that was not named is the checkout's already.
        if self.repository.is_some()
            && !self
                .checkout_repository()
                .is_ok_and(|checkout| same_repository(&checkout.value, &repository.value))
        {
            return Err(GitHubPublisherError::UnnamedPullRequest(
                repository.value.clone(),
            ));
        }
        if let Some(pull_request) = gh_output(
            &["pr", "view", "--json", "number", "-q", ".number"],
            &self.repo_root,
        )
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        {
            return Ok(ResolvedValue::new(pull_request, "gh pr view"));
        }
        let branch = command_output("git", &["branch", "--show-current"], &self.repo_root)?;
        parse_pull_request_from_branch(&branch)
            .map(|pull_request| ResolvedValue::new(pull_request, "branch name"))
            .ok_or(GitHubPublisherError::MissingPullRequest)
    }

    /// The credential source the preview names, checked in the provider's lookup order for
    /// github.com (`GITHUB_TOKEN`, `GH_TOKEN`, then `gh`) whatever the repository's host.
    fn auth_source_for_preview(&self) -> String {
        if env_token("GITHUB_TOKEN").is_some() {
            return "GITHUB_TOKEN env var".to_string();
        }
        if env_token("GH_TOKEN").is_some() {
            return "GH_TOKEN env var".to_string();
        }
        if gh_output(&["auth", "status"], &self.repo_root).is_ok() {
            return "GitHub CLI".to_string();
        }
        "unresolved; submit requires GITHUB_TOKEN, GH_TOKEN, or gh auth login".to_string()
    }
}

#[derive(Debug, Clone)]
struct ResolvedValue<T> {
    value: T,
    source: &'static str,
}

impl<T> ResolvedValue<T> {
    const fn new(value: T, source: &'static str) -> Self {
        Self { value, source }
    }
}

fn env_token(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn gh_output(args: &[&str], cwd: &Path) -> Result<String, GitHubPublisherError> {
    command_output("gh", args, cwd)
}

fn command_output(
    program: &str,
    args: &[&str],
    cwd: &Path,
) -> Result<String, GitHubPublisherError> {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(GitHubPublisherError::Command)?;
    if !output.status.success() {
        return Err(GitHubPublisherError::CommandFailed {
            program: program.to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn parse_github_remote_url(remote: &str) -> Option<String> {
    let trimmed = remote.trim().trim_end_matches(".git");
    if let Some(path) = trimmed.strip_prefix("git@github.com:") {
        return owner_repo_from_path(path);
    }
    if let Some(path) = trimmed.strip_prefix("https://github.com/") {
        return owner_repo_from_path(path);
    }
    if let Some(path) = trimmed.strip_prefix("ssh://git@github.com/") {
        return owner_repo_from_path(path);
    }
    None
}

fn owner_repo_from_path(path: &str) -> Option<String> {
    let (owner, repo) = path.trim_end_matches('/').split_once('/')?;
    // GitHub has no nested groups: a longer path names no repository.
    if repo.contains('/') {
        return None;
    }
    let (owner, repo) = (owner.trim(), repo.trim());
    (!owner.is_empty() && !repo.is_empty()).then(|| format!("{owner}/{repo}"))
}

fn parse_pull_request_from_branch(branch: &str) -> Option<u64> {
    branch
        .trim()
        .strip_prefix("pull/")
        .and_then(|rest| rest.split('/').next())
        .or_else(|| branch.trim().strip_prefix("pr/"))
        .and_then(|value| value.parse().ok())
}

/// Option `key` as a text; `None` when it is absent or empty.
fn string_option(
    value: &serde_json::Value,
    key: &'static str,
) -> Result<Option<String>, GitHubPublisherError> {
    match value.get(key) {
        None => Ok(None),
        Some(serde_json::Value::String(text)) => {
            Ok(Some(text.clone()).filter(|text| !text.is_empty()))
        }
        Some(other) => Err(invalid_option(key, "a text", other)),
    }
}

/// The `pull_request` option: a number, or a text that holds one.
fn pull_request_option(value: &serde_json::Value) -> Result<Option<u64>, GitHubPublisherError> {
    const KEY: &str = "pull_request";
    let number = match value.get(KEY) {
        None => return Ok(None),
        Some(serde_json::Value::String(text)) if text.is_empty() => return Ok(None),
        Some(serde_json::Value::String(text)) => text.parse().ok(),
        Some(other) => other.as_u64(),
    };
    number
        .filter(|number| *number > 0)
        .map(Some)
        .ok_or_else(|| invalid_option(KEY, "a pull request number", &value[KEY]))
}

/// Option `key` as a boolean or its name; `None` when it is absent or empty.
fn bool_option(
    value: &serde_json::Value,
    key: &'static str,
) -> Result<Option<bool>, GitHubPublisherError> {
    match value.get(key) {
        None => Ok(None),
        Some(serde_json::Value::Bool(value)) => Ok(Some(*value)),
        Some(serde_json::Value::String(text)) if text.is_empty() => Ok(None),
        Some(serde_json::Value::String(text)) if text.eq_ignore_ascii_case("true") => {
            Ok(Some(true))
        }
        Some(serde_json::Value::String(text)) if text.eq_ignore_ascii_case("false") => {
            Ok(Some(false))
        }
        Some(other) => Err(invalid_option(key, "true or false", other)),
    }
}

fn invalid_option(key: &str, expected: &str, value: &serde_json::Value) -> GitHubPublisherError {
    GitHubPublisherError::InvalidOption(format!("{key} must be {expected}, not {value}"))
}

#[derive(Debug, Error)]
enum GitHubPublisherError {
    #[error(
        "missing GitHub repository; pass repository option or run from a GitHub repo with gh/git configured"
    )]
    MissingRepository,
    #[error(
        "missing GitHub pull request; pass pull_request option or run from a PR branch with gh/git configured"
    )]
    MissingPullRequest,
    #[error(
        "no pull request named in {0}; pass the pull_request option (the number of the reviewed or \
         checked out pull request belongs to another repository)"
    )]
    UnnamedPullRequest(String),
    #[error("invalid option: {0}")]
    InvalidOption(String),
    #[error("command failed to start: {0}")]
    Command(#[from] std::io::Error),
    #[error("command {program} failed: {stderr}")]
    CommandFailed { program: String, stderr: String },
    #[error("comments outside the diff (fallback_file_comments_to_summary is off): {0:?}")]
    UnmappableComments(Vec<String>),
    #[error("{0}")]
    Provider(#[from] ProviderCallError),
}

bcode_plugin_sdk::declared_plugin!(
    GitHubReviewPublisherPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            review_source_contract::SERVICE_DESCRIPTOR,
            bcode_code_review_models::bpdl::SERVICE_PACKAGES
        ),
        (
            review_publisher_contract::SERVICE_DESCRIPTOR,
            bcode_code_review_models::bpdl::SERVICE_PACKAGES
        ),
        (
            review_importer_contract::SERVICE_DESCRIPTOR,
            bcode_code_review_models::bpdl::SERVICE_PACKAGES
        ),
    ],
);

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_code_review_models::{
        DiffSide, DraftComment, Participant, RemoteComment, ReviewBundleLine, ReviewBundleThread,
        ReviewLineKind, ReviewTarget, ReviewThreadKind, ReviewThreadSeverity,
    };

    #[test]
    fn manifest_uses_external_publisher_interface() {
        let manifest = github_manifest();

        assert_eq!(manifest.id, PUBLISHER_ID);
        assert!(manifest.capabilities.supports_inline_comments);
        assert!(manifest.options_schema.get("properties").is_some());
    }

    #[test]
    fn parses_required_options() {
        let options = GitHubPublishOptions::from_json(
            &serde_json::json!({
                "repository": "owner/repo",
                "pull_request": "123"
            }),
            &empty_bundle(),
        )
        .expect("parse options");

        assert_eq!(options.repository.as_deref(), Some("owner/repo"));
        assert_eq!(options.pull_request, Some(123));
        assert_eq!(options.submit_event, DEFAULT_SUBMIT_EVENT);
        assert_eq!(options.verdict(), ReviewVerdict::Comment);
    }

    /// A bundle of pull request 42, with a thread that belongs in the summary.
    fn targeted_bundle() -> ReviewBundle {
        let mut summary_only = review_thread(bundle_line(ReviewLineKind::Context, None, Some(7)));
        summary_only.summary_only = true;
        ReviewBundle {
            pull_request: Some(bcode_code_review_models::ReviewPullRequestTarget {
                provider: bcode_code_review_github::PROVIDER_ID.to_string(),
                repository: "owner/stacked".to_string(),
                number: 42,
            }),
            threads: vec![summary_only],
            ..empty_bundle()
        }
    }

    #[test]
    fn a_number_and_a_text_both_name_the_pull_request() {
        for named in [serde_json::json!(7), serde_json::json!("7")] {
            let options = GitHubPublishOptions::from_json(
                &serde_json::json!({ "pull_request": named }),
                &targeted_bundle(),
            )
            .expect("options");
            assert_eq!(options.pull_request, Some(7), "{named}");
        }
        for unnamed in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({ "pull_request": "", "repository": "" }),
        ] {
            let options =
                GitHubPublishOptions::from_json(&unnamed, &targeted_bundle()).expect("options");
            assert_eq!(options.pull_request, Some(42), "{unnamed}");
            assert_eq!(options.repository.as_deref(), Some("owner/stacked"));
        }
    }

    #[test]
    fn fallbacks_take_booleans_and_their_names() {
        let read = |value: serde_json::Value| {
            let options = GitHubPublishOptions::from_json(
                &serde_json::json!({
                    "fallback_file_comments_to_summary": value,
                    "fallback_unmapped_to_summary": value,
                }),
                &empty_bundle(),
            )
            .expect("options");
            (
                options.fallback_file_comments_to_summary,
                options.fallback_unmapped_to_summary,
            )
        };
        assert_eq!(read(serde_json::json!(false)), (false, false));
        assert_eq!(read(serde_json::json!("False")), (false, false));
        assert_eq!(read(serde_json::json!(true)), (true, true));
        assert_eq!(read(serde_json::json!("true")), (true, true));
        assert_eq!(read(serde_json::json!("")), (true, false), "the defaults");
    }

    /// Run the calling test, `name`, again in a process that finds the stand-in for `gh` and no
    /// token: every request goes to the stand-in, none to GitHub. Returns whether this is that
    /// process.
    fn with_stand_in_gh(name: &str) -> bool {
        const MARK: &str = "BCODE_TEST_STAND_IN_GH";
        if env::var_os(MARK).is_some() {
            return true;
        }
        let bin = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packages/forge/tests/fixtures/bin"
        );
        let path = env::var("PATH").unwrap_or_default();
        let output = Command::new(env::current_exe().expect("test binary"))
            .args([&format!("tests::{name}"), "--exact", "--nocapture"])
            .env(MARK, "1")
            .env("PATH", format!("{bin}:{path}"))
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .output()
            .expect("run the test again");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    /// The pull request that `options` name in a checkout (`setup` has its directory) of
    /// `github.com/owner/repo`, on the branch of pull request 9, for a review without a target.
    fn checked_out(
        options: &serde_json::Value,
        setup: impl FnOnce(&Path),
    ) -> Result<(String, u64), GitHubPublisherError> {
        let dir = tempfile::tempdir().expect("tempdir");
        for args in [
            &["init", "--quiet", "--initial-branch=pr/9"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/owner/repo.git",
            ],
        ] {
            command_output("git", args, dir.path()).expect("git");
        }
        std::fs::create_dir(dir.path().join("answers")).expect("answers");
        setup(dir.path());
        let options = GitHubPublishOptions::for_import(options, dir.path(), None)?;
        let repository = options.resolve_repository()?;
        let number = options.resolve_pull_request(&repository)?;
        Ok((repository.value, number.value))
    }

    #[test]
    fn another_repository_does_not_take_the_reviewed_pull_requests_number() {
        let read = |repository: &str, number: Option<u64>| {
            let mut options = serde_json::json!({ "repository": repository });
            if let Some(number) = number {
                options["pull_request"] = serde_json::json!(number);
            }
            GitHubPublishOptions::from_json(&options, &targeted_bundle())
                .map(|options| options.pull_request)
        };
        for other in ["owner/other", "ghe.example.com/owner/stacked"] {
            let error = read(other, None).expect_err(other);
            assert!(
                matches!(error, GitHubPublisherError::UnnamedPullRequest(_)),
                "{error:?}"
            );
            assert!(error.to_string().contains("pull_request"), "{error}");
            assert_eq!(read(other, Some(7)).expect("named"), Some(7));
        }
        for same in ["owner/stacked", "Owner/Stacked", "github.com/owner/stacked"] {
            assert_eq!(read(same, None).expect("the target's"), Some(42), "{same}");
        }
    }

    #[test]
    fn another_repository_does_not_take_the_checkouts_pull_request() {
        if !with_stand_in_gh("another_repository_does_not_take_the_checkouts_pull_request") {
            return;
        }
        let repository = |name: &str| serde_json::json!({ "repository": name });
        let refused = |outcome: Result<(String, u64), GitHubPublisherError>| {
            assert!(
                matches!(outcome, Err(GitHubPublisherError::UnnamedPullRequest(_))),
                "{outcome:?}"
            );
        };
        // From the branch's name.
        assert_eq!(
            checked_out(&serde_json::json!({}), |_| {}).expect("detected"),
            ("owner/repo".to_string(), 9)
        );
        assert_eq!(
            checked_out(&repository("Owner/repo"), |_| {})
                .expect("same")
                .1,
            9
        );
        refused(checked_out(&repository("owner/other"), |_| {}));
        // From `gh pr view`, in a checkout of an Enterprise repository of the same name.
        let enterprise = |dir: &Path| {
            std::fs::write(
                dir.join("answers/repo-view"),
                "https://ghe.example.com/owner/repo\n",
            )
            .expect("repository");
            std::fs::write(dir.join("answers/pr-view"), "5\n").expect("pull request");
        };
        assert_eq!(
            checked_out(&serde_json::json!({}), enterprise).expect("detected"),
            ("ghe.example.com/owner/repo".to_string(), 5)
        );
        refused(checked_out(&repository("owner/repo"), enterprise));
    }

    /// Submit [`targeted_bundle`] with `options` in a new directory where the stand-in for `gh`
    /// prints `answers`; the outcome, and what each request held.
    fn submit(
        options: serde_json::Value,
        answers: &[serde_json::Value],
    ) -> (
        Result<PublishReviewResponse, GitHubPublisherError>,
        Vec<serde_json::Value>,
    ) {
        submit_accepting(false, options, answers)
    }

    /// [`submit`], where the reviewer accepted (`moved`) that the pull request moved.
    fn submit_accepting(
        moved: bool,
        options: serde_json::Value,
        answers: &[serde_json::Value],
    ) -> (
        Result<PublishReviewResponse, GitHubPublisherError>,
        Vec<serde_json::Value>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("answers")).expect("answers");
        for (index, answer) in answers.iter().enumerate() {
            std::fs::write(
                dir.path().join(format!("answers/{}.out", index + 1)),
                answer.to_string(),
            )
            .expect("answer");
        }
        let request = ExternalPublishReviewRequest {
            bundle: ReviewBundle {
                repo_root: dir.path().display().to_string(),
                ..targeted_bundle()
            },
            options,
            moved_head_accepted: moved,
        };
        let outcome = submit_for_request(&request);
        let sent = (1..)
            .map_while(|call| std::fs::read(dir.path().join(format!("calls/{call}/input"))).ok())
            .map(|input| serde_json::from_slice(&input).expect("request"))
            .collect();
        (outcome, sent)
    }

    #[test]
    fn a_review_goes_to_the_pull_request_named_by_a_number() {
        if !with_stand_in_gh("a_review_goes_to_the_pull_request_named_by_a_number") {
            return;
        }
        let answers = [
            serde_json::json!({ "data": { "repository": { "pullRequest":
                { "id": "PR7", "headRefOid": "abc" } } } }),
            serde_json::json!({ "data": { "addPullRequestReview": { "pullRequestReview":
                { "id": "R1", "url": "https://github.test/r1" } } } }),
        ];
        let (outcome, sent) = submit(serde_json::json!({ "pull_request": 7 }), &answers);
        assert_eq!(
            outcome.expect("submitted").output.as_deref(),
            Some("https://github.test/r1")
        );
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["variables"]["number"], 7);
        assert_eq!(sent[1]["variables"]["input"]["pullRequestId"], "PR7");
    }

    #[test]
    fn a_pull_request_that_moved_is_published_to_only_when_asked_for() {
        if !with_stand_in_gh("a_pull_request_that_moved_is_published_to_only_when_asked_for") {
            return;
        }
        let answers = [
            serde_json::json!({ "data": { "repository": { "pullRequest":
                { "id": "PR42", "headRefOid": "def" } } } }),
            serde_json::json!({ "data": { "addPullRequestReview": { "pullRequestReview":
                { "id": "R1", "url": "https://github.test/r1" } } } }),
        ];
        let (outcome, sent) = submit(serde_json::json!({}), &answers);
        let error = outcome.expect_err("moved").to_string();
        for named in ["abc", "def", "publish_when_moved"] {
            assert!(error.contains(named), "{error}");
        }
        assert_eq!(sent.len(), 1, "only the pull request was read");

        let asked_for = serde_json::json!({ "publish_when_moved": true });
        let (outcome, sent) = submit(asked_for.clone(), &answers);
        outcome.expect("published");
        assert_eq!(sent[1]["variables"]["input"]["commitOID"], "abc");
        // Said in the app when it asked, and not as an option.
        let (outcome, sent) = submit_accepting(true, serde_json::json!({}), &answers);
        outcome.expect("published");
        assert_eq!(sent[1]["variables"]["input"]["commitOID"], "abc");

        // GitHub may not take a review of the old commit any more; the option is on already.
        let refused = serde_json::json!({ "data": { "addPullRequestReview": null },
            "errors": [{ "message": "commitOID is not part of the pull request" }] });
        let (outcome, _) = submit(asked_for, &[answers[0].clone(), refused]);
        let error = outcome.expect_err("refused").to_string();
        assert!(error.contains("not part of the pull request"), "{error}");
        assert!(!error.contains("publish_when_moved"), "{error}");
    }

    #[test]
    fn options_of_another_type_are_refused_before_anything_is_sent() {
        if !with_stand_in_gh("options_of_another_type_are_refused_before_anything_is_sent") {
            return;
        }
        let mut refused = vec![serde_json::json!([]), serde_json::json!("7")];
        for value in [
            serde_json::json!(null),
            serde_json::json!(true),
            serde_json::json!(7.5),
            serde_json::json!(-7),
            serde_json::json!(0),
            serde_json::json!([7]),
            serde_json::json!({ "number": 7 }),
            serde_json::json!("seven"),
        ] {
            refused.push(serde_json::json!({ "pull_request": value }));
        }
        for key in [
            "repository",
            "submit_event",
            "summary",
            "fallback_file_comments_to_summary",
            "fallback_unmapped_to_summary",
            "publish_when_moved",
        ] {
            refused.push(serde_json::json!({ key: 7 }));
            refused.push(serde_json::json!({ key: ["owner/repo"] }));
        }
        for options in refused {
            let (outcome, sent) = submit(options.clone(), &[]);
            assert!(
                matches!(outcome, Err(GitHubPublisherError::InvalidOption(_))),
                "{options}: {outcome:?}"
            );
            assert_eq!(sent, [] as [serde_json::Value; 0], "{options}");
        }
        // Turned off by a boolean, the fallback no longer takes the bundle's summary thread.
        let (outcome, sent) = submit(
            serde_json::json!({ "fallback_file_comments_to_summary": false }),
            &[],
        );
        assert!(
            matches!(outcome, Err(GitHubPublisherError::UnmappableComments(_))),
            "{outcome:?}"
        );
        assert_eq!(sent, [] as [serde_json::Value; 0]);
    }

    #[test]
    fn submit_events_map_to_neutral_verdicts() {
        let verdict = |event: &str| {
            GitHubPublishOptions::from_json(
                &serde_json::json!({ "submit_event": event }),
                &empty_bundle(),
            )
            .expect("options")
            .verdict()
        };
        assert_eq!(verdict("approve"), ReviewVerdict::Approve);
        assert_eq!(verdict("REQUEST_CHANGES"), ReviewVerdict::RequestChanges);
        assert_eq!(verdict("COMMENT"), ReviewVerdict::Comment);
        assert!(
            GitHubPublishOptions::from_json(
                &serde_json::json!({ "submit_event": "MERGE" }),
                &empty_bundle()
            )
            .is_err()
        );
    }

    #[test]
    fn submissions_carry_the_body_and_the_unplaced_policy() {
        let options = GitHubPublishOptions::from_json(
            &serde_json::json!({ "submit_event": "APPROVE", "fallback_unmapped_to_summary": true }),
            &empty_bundle(),
        )
        .expect("options");
        let request = submit_request(&options, &empty_bundle(), "owner/repo", 9);
        assert_eq!(request.verdict, ReviewVerdict::Approve);
        assert_eq!(request.body, "", "an approval needs no body");
        assert!(request.unplaced_into_body);
        assert_eq!(request.pull.repository.as_deref(), Some("owner/repo"));
        assert_eq!(request.pull.number, 9);

        let options = GitHubPublishOptions::from_json(&serde_json::json!({}), &empty_bundle())
            .expect("options");
        let request = submit_request(&options, &empty_bundle(), "owner/repo", 9);
        assert_eq!(request.body, "Bcode review");
        assert!(!request.unplaced_into_body);
    }

    #[test]
    fn importer_manifest_uses_read_only_import_interface() {
        let manifest = github_importer_manifest();

        assert_eq!(manifest.id, PUBLISHER_ID);
        assert!(manifest.description.contains("read-only"));
        assert_eq!(
            bcode_code_review_models::review_importer_contract::INTERFACE_ID_STR,
            "review-importer/v1"
        );
    }

    #[test]
    fn imported_thread_maps_exactly_to_current_diff_line() {
        let request = import_request(vec![added(42)]);
        let response = import_threads(&request, &[remote_thread("T1", Some(42), 1)]);

        assert_eq!(response.warnings, [] as [String; 0]);
        let thread = response.threads.first().expect("imported thread");
        assert_eq!(thread.state, ExternalReviewThreadState::Open);
        assert_eq!(thread.identity.external_id, "thread:T1");
        assert_eq!(thread.mapping.status, ExternalAnchorMappingStatus::Exact);
        assert_eq!(
            thread
                .mapping
                .anchor
                .as_ref()
                .and_then(|anchor| anchor.new_line),
            Some(42)
        );
        assert_eq!(thread.comments[0].author_label.as_deref(), Some("reviewer"));
        assert_eq!(thread.comments[0].created_at_ms, Some(1));
    }

    #[test]
    fn resolved_threads_import_resolved() {
        let request = import_request(vec![added(42)]);
        let mut thread = remote_thread("T1", Some(42), 1);
        thread.resolved = true;
        let response = import_threads(&request, &[thread]);

        assert_eq!(
            response.threads.first().expect("thread").state,
            ExternalReviewThreadState::Resolved
        );
    }

    #[test]
    fn outdated_state_takes_precedence_over_resolved() {
        let request = import_request(vec![added(42)]);
        let mut thread = remote_thread("T1", Some(42), 1);
        thread.resolved = true;
        thread.outdated = true;
        let response = import_threads(&request, &[thread]);

        let thread = response.threads.first().expect("thread");
        assert_eq!(thread.state, ExternalReviewThreadState::Outdated);
        assert_eq!(
            thread.mapping.status,
            ExternalAnchorMappingStatus::Approximate
        );
    }

    #[test]
    fn outdated_import_is_preserved_as_unmappable_without_losing_replies() {
        let request = import_request(Vec::new());
        let response = import_threads(&request, &[remote_thread("T1", None, 2)]);

        assert_eq!(response.threads.len(), 1);
        let thread = response.threads.first().expect("imported thread");
        assert_eq!(thread.state, ExternalReviewThreadState::Outdated);
        assert_eq!(
            thread.mapping.status,
            ExternalAnchorMappingStatus::Unmappable
        );
        assert_eq!(thread.comments.len(), 2);
        assert_eq!(response.warnings.len(), 1);
    }

    fn added(line: u32) -> bcode_code_review_models::ReviewLine {
        bcode_code_review_models::ReviewLine {
            kind: ReviewLineKind::Added,
            old_line: None,
            new_line: Some(line),
            content: "added".to_string(),
        }
    }

    fn remote_thread(id: &str, line: Option<u32>, comments: u64) -> RemoteThread {
        RemoteThread {
            id: id.to_string(),
            anchor: RemoteAnchor {
                path: "src/lib.rs".to_string(),
                side: DiffSide::New,
                line,
                ..RemoteAnchor::default()
            },
            resolved: false,
            outdated: false,
            can_reply: true,
            can_resolve: true,
            comments: (1..=comments)
                .map(|index| RemoteComment {
                    id: format!("C{index}"),
                    author: Participant {
                        login: "reviewer".to_string(),
                        ..Participant::default()
                    },
                    body: format!("comment {index}"),
                    created_at_ms: Some(index),
                    updated_at_ms: Some(index),
                    url: Some(format!("https://github.test/comment/{index}")),
                    review_id: None,
                })
                .collect(),
        }
    }

    fn import_request(
        lines: Vec<bcode_code_review_models::ReviewLine>,
    ) -> ExternalReviewImportRequest {
        ExternalReviewImportRequest {
            pull_request: None,
            repo_root: "/repo".to_owned(),
            files: vec![bcode_code_review_models::ReviewFile {
                old_path: None,
                new_path: Some("src/lib.rs".to_string()),
                status: bcode_code_review_models::ReviewFileStatus::Modified,
                additions: 1,
                deletions: 0,
                hunks: vec![bcode_code_review_models::ReviewHunk {
                    old_start: 1,
                    old_count: 0,
                    new_start: 42,
                    new_count: 1,
                    heading: None,
                    lines,
                }],
                is_binary: false,
            }],
            options: serde_json::json!({}),
        }
    }

    #[test]
    fn preview_is_local_and_does_not_require_submit_auth_or_http() {
        let mut bundle = empty_bundle();
        bundle.threads = vec![review_thread(bundle_line(
            ReviewLineKind::Added,
            None,
            Some(42),
        ))];
        let request = ExternalPublishReviewRequest {
            bundle,
            options: serde_json::json!({
                "repository": "owner/repo",
                "pull_request": "123",
            }),
            moved_head_accepted: false,
        };

        let response = preview_for_request(&request).expect("offline preview");

        assert_eq!(response.publisher_id, PUBLISHER_ID);
        assert!(response.preview.contains("GitHub PR review preview"));
        assert!(response.preview.contains("owner/repo"));
        assert!(response.preview.contains("`src/lib.rs` line 42"));
    }

    #[test]
    fn preview_targets_the_bundles_pull_request_and_summarizes_summary_only_threads() {
        let mut summary_only = review_thread(bundle_line(ReviewLineKind::Context, None, Some(7)));
        summary_only.summary_only = true;
        summary_only.thread_id = "whole-stack".to_string();
        let mut bundle = empty_bundle();
        bundle.pull_request = Some(bcode_code_review_models::ReviewPullRequestTarget {
            provider: bcode_code_review_github::PROVIDER_ID.to_string(),
            repository: "owner/stacked".to_string(),
            number: 42,
        });
        bundle.threads = vec![
            review_thread(bundle_line(ReviewLineKind::Added, None, Some(3))),
            summary_only,
        ];
        let request = ExternalPublishReviewRequest {
            bundle: bundle.clone(),
            options: serde_json::json!({}),
            moved_head_accepted: false,
        };
        let response = preview_for_request(&request).expect("offline preview");
        assert!(
            response.preview.contains("`owner/stacked`"),
            "{}",
            response.preview
        );
        assert!(response.preview.contains("`#42`"), "{}", response.preview);
        assert!(response.preview.contains("Inline comments: `1`"));
        assert!(
            response
                .preview
                .contains("Repository comments in summary: `1`")
        );

        // Options still win over the target; a target of another provider is ignored.
        let request = ExternalPublishReviewRequest {
            bundle: bundle.clone(),
            options: serde_json::json!({ "repository": "owner/other", "pull_request": "7" }),
            moved_head_accepted: false,
        };
        let response = preview_for_request(&request).expect("preview");
        assert!(response.preview.contains("`owner/other`") && response.preview.contains("`#7`"));
        bundle.pull_request.as_mut().unwrap().provider = "elsewhere".to_string();
        let options =
            GitHubPublishOptions::from_json(&serde_json::json!({}), &bundle).expect("options");
        assert_eq!((options.repository, options.pull_request), (None, None));
    }

    #[test]
    fn preview_reports_unmappable_and_resolved_comments() {
        let mut resolved = review_thread(bundle_line(ReviewLineKind::Added, None, Some(42)));
        resolved.resolved_at_ms = Some(123);
        let mut bundle = empty_bundle();
        bundle.threads = vec![
            review_thread(bundle_line(ReviewLineKind::Context, None, None)),
            resolved,
        ];
        let request = ExternalPublishReviewRequest {
            bundle,
            options: serde_json::json!({
                "repository": "owner/repo",
                "pull_request": "123"
            }),
            moved_head_accepted: false,
        };

        let response = preview_for_request(&request).expect("preview");

        assert!(response.preview.contains("## Warnings"));
        assert!(response.preview.contains("not on a diff line"));
        assert!(response.preview.contains("skipped 1 resolved"));
        assert!(response.preview.contains("Inline comments: `0`"));
    }

    #[test]
    fn parses_fallback_unmapped_option() {
        let options = GitHubPublishOptions::from_json(
            &serde_json::json!({
                "repository": "owner/repo",
                "pull_request": "123",
                "fallback_unmapped_to_summary": "true"
            }),
            &empty_bundle(),
        )
        .expect("parse options");

        assert!(options.fallback_unmapped_to_summary);
    }

    #[test]
    fn parses_github_remote_urls() {
        assert_eq!(
            parse_github_remote_url("git@github.com:owner/repo.git").as_deref(),
            Some("owner/repo")
        );
        assert_eq!(
            parse_github_remote_url("https://github.com/owner/repo.git").as_deref(),
            Some("owner/repo")
        );
        assert_eq!(
            parse_github_remote_url("https://github.com/owner/repo/").as_deref(),
            Some("owner/repo")
        );
        assert_eq!(
            parse_github_remote_url("https://github.com/group/owner/repo.git"),
            None
        );
    }

    #[test]
    fn parses_pull_request_branch_names() {
        assert_eq!(parse_pull_request_from_branch("pull/123/head"), Some(123));
        assert_eq!(parse_pull_request_from_branch("pr/456"), Some(456));
    }

    fn empty_bundle() -> ReviewBundle {
        ReviewBundle {
            pull_request: None,
            review_id: "review".to_string(),
            title: "Review".to_string(),
            repo_root: "/repo".to_owned(),
            target: ReviewTarget::WorkingTreeUnstaged,
            surfaces: Vec::new(),
            files: Vec::new(),
            threads: Vec::new(),
            generated_at_ms: 1,
            head_oid: Some("abc".to_string()),
        }
    }

    fn bundle_line(
        kind: ReviewLineKind,
        old_line: Option<u32>,
        new_line: Option<u32>,
    ) -> ReviewBundleLine {
        ReviewBundleLine {
            file_path: "src/lib.rs".to_string(),
            kind,
            old_line,
            new_line,
            diff_row: 1,
            content: String::new(),
            surface_id: None,
            source_id: None,
        }
    }

    fn review_thread(line: ReviewBundleLine) -> ReviewBundleThread {
        let anchor = DraftAnchor {
            kind: ReviewAnchorKind::Range,
            file_path: line.file_path.clone(),
            diff_row: line.diff_row,
            start_diff_row: None,
            end_diff_row: None,
            old_start: None,
            old_end: None,
            new_start: line.new_line,
            new_end: line.new_line,
            old_line: line.old_line,
            new_line: line.new_line,
            line_kind: line.kind,
            is_file_anchor: false,
            surface_id: None,
            source_id: None,
            group: None,
            head_oid: None,
            blob_oid: None,
            other_blob_oid: None,
            reply_to: None,
        };
        ReviewBundleThread {
            summary_only: false,
            outdated: false,
            thread_id: "thread".to_string(),
            anchor: anchor.clone(),
            comments: vec![DraftComment {
                comment_id: "comment".to_string(),
                thread_id: "thread".to_string(),
                anchor,
                body: "comment body".to_string(),
                created_at_ms: 1,
                updated_at_ms: 1,
                session_id: None,
                resolved_at_ms: None,
                thread_kind: ReviewThreadKind::Note,
                severity: ReviewThreadSeverity::Info,
            }],
            session_id: None,
            resolved_at_ms: None,
            selected_lines: vec![line],
            selected_diff_lines: Vec::new(),
            hunk_context: Vec::new(),
        }
    }
}
