//! Links of agent-authored guide pages (see `docs/agent-authored-guides.md`).
//!
//! An attached page links code with ordinary hyperlinks. [`parse_href`] reads an `href` into a
//! [`LinkTarget`]; [`resolve`] decides what it names in the review, through the same
//! [`CitationReader`] citation checks use:
//!
//! * a file and range becomes a [`CitationRequest`] naming its exact source and side, which
//!   [`super::cite::check_citation`] then checks (with the link's excerpt as the quote);
//! * a layer, another page or an anchor of the same page becomes a navigation target;
//! * what looks like a code link but cannot name anything is [`Resolution::Broken`] with a
//!   code and an actionable message;
//! * anything else stays an ordinary link ([`Resolution::Keep`]).

use super::cite::{CitationReader, CiteSource, DiffFile};
use bcode_code_review_models::{CitationRequest, ReviewLineSide, RevisionRef};
use std::collections::{BTreeMap, BTreeSet};

/// Longest `href` read as a review link; longer ones stay ordinary links.
pub const MAX_HREF_BYTES: usize = 2 * 1024;
/// Shortest hexadecimal prefix that names a commit.
pub const MIN_SHA_PREFIX: usize = 7;

/// Broken: the revision names nothing the review is pinned to.
pub const LINK_UNKNOWN_REVISION: &str = "unknown_revision";
/// Broken: the layer named by `?layer=` / `?pr=` / `?source=` is not in the review.
pub const LINK_UNKNOWN_LAYER: &str = "unknown_layer";
/// Broken: a `page:` link names a page the guide does not have.
pub const LINK_UNKNOWN_PAGE: &str = "unknown_page";
/// Broken: the path is not in the review and completes to several changed files.
pub const LINK_AMBIGUOUS_PATH: &str = "ambiguous_path";
/// Broken: a file link without a range names a path that does not exist.
pub const LINK_PATH_NOT_FOUND: &str = "path_not_found";
/// Broken: a GitHub permalink whose ref and path cannot be told apart.
pub const LINK_UNKNOWN_REF: &str = "unknown_ref";

/// A file link as written.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileLink {
    /// Repository-relative path (normalized), or for a GitHub permalink the ref and the path
    /// together (`main/src/a.rs`), split when resolved.
    pub path: String,
    /// The lines, 1-based and inclusive.
    pub lines: Option<(u32, u32)>,
    /// The side asked for (`?side=`, `@base`, `@head`).
    pub side: Option<ReviewLineSide>,
    /// The revision asked for (`@<rev>`).
    pub revision: Option<String>,
    /// The layer or source asked for (`?layer=`, `?pr=`, `?source=`).
    pub layer: Option<String>,
    /// For a GitHub permalink, the repository (`owner/name`); [`Self::path`] then starts with
    /// the ref.
    pub github: Option<String>,
}

impl FileLink {
    /// Whether the link says it means code (a range, a revision, a side, a layer, or a GitHub
    /// permalink), so failing to resolve it is broken rather than an ordinary link.
    #[must_use]
    pub const fn is_explicit(&self) -> bool {
        self.lines.is_some()
            || self.revision.is_some()
            || self.side.is_some()
            || self.layer.is_some()
            || self.github.is_some()
    }
}

/// What an `href` names, before it is resolved against a review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    /// A file, optionally a range of it.
    File(FileLink),
    /// A layer (pull request) of a stack, with the repository a pull request URL named.
    Layer {
        /// The pull request number.
        number: u64,
        /// For a GitHub URL, its repository (`owner/name`).
        github: Option<String>,
    },
    /// Another page of the guide.
    Page {
        /// The page id.
        page_id: String,
        /// An element of it.
        anchor: Option<String>,
    },
    /// An element of the same page.
    Anchor(String),
    /// Anything else: an ordinary link.
    External,
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// A repository-relative path: `\` as `/`, leading `/` and `./` and `.` segments dropped.
/// `None` for an empty path or one with a `..` segment.
#[must_use]
pub fn normalize_path(path: &str) -> Option<String> {
    let path = decode(path).replace('\\', "/");
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The lines of a `#L40`, `#L40-L58`, `#L40-58`, `#L40:L58` or `#L40C3-L58C9` fragment.
#[must_use]
pub fn parse_lines(fragment: &str) -> Option<(u32, u32)> {
    fn line(text: &str) -> Option<u32> {
        let text = text.strip_prefix(['L', 'l']).unwrap_or(text);
        let digits = text
            .split_once(['C', 'c'])
            .map_or(text, |(digits, _column)| digits);
        digits.parse::<u32>().ok().filter(|line| *line > 0)
    }
    let fragment = fragment.strip_prefix(['L', 'l'])?;
    let (start, end) = fragment
        .split_once('-')
        .or_else(|| fragment.split_once(':'))
        .unwrap_or((fragment, fragment));
    Some((line(start)?, line(end)?))
}

/// The `?query` and `#fragment` of an href in either order, and what precedes them.
fn split_suffixes(href: &str) -> (&str, Option<&str>, Option<&str>) {
    let Some(first) = href.find(['?', '#']) else {
        return (href, None, None);
    };
    let (head, rest) = href.split_at(first);
    let (query, fragment) = rest.strip_prefix('?').map_or_else(
        || {
            let rest = &rest[1..];
            rest.split_once('?')
                .map_or((None, Some(rest)), |(fragment, query)| {
                    (Some(query), Some(fragment))
                })
        },
        |rest| {
            rest.split_once('#')
                .map_or((Some(rest), None), |(query, fragment)| {
                    (Some(query), Some(fragment))
                })
        },
    );
    (head, query, fragment)
}

fn query_pairs(query: Option<&str>) -> BTreeMap<String, String> {
    let mut pairs = BTreeMap::new();
    for pair in query.unwrap_or_default().split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode(key).to_ascii_lowercase();
        if !key.is_empty() {
            pairs.entry(key).or_insert_with(|| decode(value));
        }
    }
    pairs
}

fn side_of(value: &str) -> Option<ReviewLineSide> {
    match value.trim().to_ascii_lowercase().as_str() {
        "old" | "base" | "left" => Some(ReviewLineSide::Old),
        "new" | "head" | "right" => Some(ReviewLineSide::New),
        _ => None,
    }
}

fn pull_number(text: &str) -> Option<u64> {
    let text = text.trim();
    let digits = text.strip_prefix('#').unwrap_or(text);
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// The repository and the rest of a `https://github.com/<owner>/<repo>/<rest>` URL.
fn github_parts(href: &str) -> Option<(String, &str)> {
    let rest = href
        .strip_prefix("https://github.com/")
        .or_else(|| href.strip_prefix("http://github.com/"))
        .or_else(|| href.strip_prefix("https://www.github.com/"))?;
    let mut parts = rest.splitn(3, '/');
    let owner = parts.next().filter(|part| !part.is_empty())?;
    let name = parts.next().filter(|part| !part.is_empty())?;
    Some((format!("{owner}/{name}"), parts.next().unwrap_or_default()))
}

/// A `https://github.com/<repository>/<rest>` link: a pull request or a blob permalink.
fn parse_github(repository: String, rest: &str) -> LinkTarget {
    let (path, query, fragment) = split_suffixes(rest);
    if let Some(pull) = path.strip_prefix("pull/") {
        let number = pull.split('/').next().unwrap_or_default();
        return pull_number(number).map_or(LinkTarget::External, |number| LinkTarget::Layer {
            number,
            github: Some(repository),
        });
    }
    let Some(path) = path.strip_prefix("blob/").and_then(normalize_path) else {
        return LinkTarget::External;
    };
    let pairs = query_pairs(query);
    LinkTarget::File(FileLink {
        path,
        lines: fragment.and_then(parse_lines),
        side: pairs.get("side").and_then(|side| side_of(side)),
        revision: None,
        layer: None,
        github: Some(repository),
    })
}

/// What an `href` names. Total: anything that is not a review link is [`LinkTarget::External`].
#[must_use]
pub fn parse_href(href: &str) -> LinkTarget {
    let href = href.trim();
    if href.is_empty() || href.len() > MAX_HREF_BYTES {
        return LinkTarget::External;
    }
    if let Some(rest) = href.strip_prefix('#') {
        if let Some(number) = pull_number(rest) {
            return LinkTarget::Layer {
                number,
                github: None,
            };
        }
        return LinkTarget::Anchor(decode(rest));
    }
    if let Some(rest) = href.strip_prefix("pr:") {
        return pull_number(rest).map_or(LinkTarget::External, |number| LinkTarget::Layer {
            number,
            github: None,
        });
    }
    if let Some(rest) = href.strip_prefix("page:") {
        let (page, anchor) = rest.split_once('#').unwrap_or((rest, ""));
        let page = decode(page.trim());
        if page.is_empty() {
            return LinkTarget::External;
        }
        return LinkTarget::Page {
            page_id: page,
            anchor: (!anchor.is_empty()).then(|| decode(anchor)),
        };
    }
    if let Some((repository, rest)) = github_parts(href) {
        return parse_github(repository, rest);
    }
    if matches!(
        bcode_page::html::classify_url(href),
        bcode_page::html::UrlKind::Absolute { .. } | bcode_page::html::UrlKind::NetworkPath
    ) {
        return LinkTarget::External;
    }
    let (head, query, fragment) = split_suffixes(href);
    // `node_modules/@types/a.ts` has no revision: an `@` right after a `/` starts a segment.
    let (path, revision) = match head.rsplit_once('@') {
        Some((path, revision))
            if !revision.is_empty() && !path.is_empty() && !path.ends_with('/') =>
        {
            (path, Some(decode(revision)))
        }
        _ => (head, None),
    };
    let Some(path) = normalize_path(path) else {
        return LinkTarget::External;
    };
    let pairs = query_pairs(query);
    let mut side = pairs.get("side").and_then(|side| side_of(side));
    let revision = match revision.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("base") => {
            side = side.or(Some(ReviewLineSide::Old));
            None
        }
        Some("head") => {
            side = side.or(Some(ReviewLineSide::New));
            None
        }
        _ => revision,
    };
    let layer = ["layer", "pr", "source"]
        .iter()
        .find_map(|key| pairs.get(*key).filter(|value| !value.trim().is_empty()))
        .cloned();
    let lines = fragment.and_then(parse_lines);
    if fragment.is_some_and(|fragment| !fragment.is_empty()) && lines.is_none() {
        // `guide.html#install` is a link to another document's anchor, not code.
        return LinkTarget::External;
    }
    LinkTarget::File(FileLink {
        path,
        lines,
        side,
        revision,
        layer,
        github: None,
    })
}

/// What a link resolves to in a review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// A file range to check as a citation (its source and side named exactly).
    Cite {
        /// The request, without a quote (the caller adds the excerpt).
        request: CitationRequest,
        /// The path as written, when it was completed to a changed file's path.
        completed_from: Option<String>,
    },
    /// A whole file of the review (a link without a range).
    File {
        /// The source read.
        source_id: String,
        /// Repository-relative path.
        path: String,
        /// The side.
        side: ReviewLineSide,
        /// The path as written, when it was completed to a changed file's path.
        completed_from: Option<String>,
    },
    /// A layer of the review.
    Layer {
        /// The pull request number.
        number: u64,
        /// The layer's source id.
        source_id: String,
    },
    /// Another page of the guide.
    Page {
        /// The page id.
        page_id: String,
        /// An element of it.
        anchor: Option<String>,
    },
    /// An element of the same page.
    Anchor(String),
    /// Looks like a review link but names nothing in it.
    Broken {
        /// Machine-readable code (`LINK_*`).
        code: &'static str,
        /// One actionable sentence.
        message: String,
    },
    /// An ordinary link.
    Keep,
}

/// What links resolve against besides the review's sources.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkContext {
    /// Repositories GitHub links may name (`owner/name`), compared case-insensitively.
    pub repositories: BTreeSet<String>,
    /// The repository (`owner/name`) of a source, by source id, where it is known.
    pub source_repositories: BTreeMap<String, String>,
    /// Ids of the pages of the guide.
    pub pages: BTreeSet<String>,
}

impl LinkContext {
    fn knows_repository(&self, repository: &str) -> bool {
        self.repositories
            .iter()
            .any(|known| known.eq_ignore_ascii_case(repository))
    }

    /// Whether `source_id` may be of `repository`: it is, or its repository is not known.
    fn may_be_of(&self, source_id: &str, repository: &str) -> bool {
        self.source_repositories
            .get(source_id)
            .is_none_or(|of| of.eq_ignore_ascii_case(repository))
    }
}

fn broken(code: &'static str, message: impl Into<String>) -> Resolution {
    Resolution::Broken {
        code,
        message: message.into(),
    }
}

fn boxed(code: &'static str, message: impl Into<String>) -> Box<Resolution> {
    Box::new(broken(code, message))
}

/// Whether `source` is the one `name` names: its id, label, or pull request number.
fn names(source: &CiteSource, name: &str) -> bool {
    let name = name.trim();
    name == source.source_id
        || (!source.label.is_empty() && name == source.label)
        || source
            .number
            .is_some_and(|number| pull_number(name) == Some(number))
}

fn sha_matches(revision: &RevisionRef, sha: &str) -> bool {
    revision
        .commit_oid()
        .is_some_and(|oid| oid.len() >= sha.len() && oid[..sha.len()].eq_ignore_ascii_case(sha))
}

fn is_sha(text: &str) -> bool {
    (MIN_SHA_PREFIX..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The source and side a revision names: a head first, then a base, then a label or number.
fn by_revision<'s>(
    sources: &'s [CiteSource],
    revision: &str,
    side: Option<ReviewLineSide>,
) -> Option<(&'s CiteSource, ReviewLineSide)> {
    let revision = revision.trim();
    if is_sha(revision) {
        let head = sources.iter().find(|s| sha_matches(&s.head, revision));
        let base = sources.iter().find(|s| sha_matches(&s.base, revision));
        return match (side, head, base) {
            (Some(ReviewLineSide::Old), _, Some(base)) | (_, None, Some(base)) => {
                Some((base, ReviewLineSide::Old))
            }
            (_, Some(head), _) => Some((head, ReviewLineSide::New)),
            _ => None,
        };
    }
    sources
        .iter()
        .find(|source| names(source, revision))
        .map(|source| (source, side.unwrap_or(ReviewLineSide::New)))
}

fn label(source: &CiteSource) -> String {
    match (source.number, source.head.commit_oid()) {
        (Some(number), Some(oid)) => format!("#{number} {}", &oid[..oid.len().min(12)]),
        (Some(number), None) => format!("#{number}"),
        (None, Some(oid)) => format!("{} {}", source.label, &oid[..oid.len().min(12)]),
        (None, None) => source.label.clone(),
    }
}

fn in_diff(files: &[DiffFile], path: &str) -> bool {
    files
        .iter()
        .any(|file| file.path == path || file.old_path.as_deref() == Some(path))
}

/// Resolve `target` against the review `reader` reads.
#[must_use]
pub fn resolve(
    reader: &dyn CitationReader,
    context: &LinkContext,
    target: &LinkTarget,
) -> Resolution {
    let sources = reader.sources();
    match target {
        LinkTarget::External => Resolution::Keep,
        LinkTarget::Anchor(anchor) => Resolution::Anchor(anchor.clone()),
        LinkTarget::Page { page_id, anchor } => {
            if context.pages.contains(page_id) {
                Resolution::Page {
                    page_id: page_id.clone(),
                    anchor: anchor.clone(),
                }
            } else {
                broken(
                    LINK_UNKNOWN_PAGE,
                    format!(
                        "the guide has no page `{page_id}`; link one of: {}",
                        context.pages.iter().cloned().collect::<Vec<_>>().join(", ")
                    ),
                )
            }
        }
        LinkTarget::Layer { number, github } => {
            if github
                .as_deref()
                .is_some_and(|repository| !context.knows_repository(repository))
            {
                return Resolution::Keep;
            }
            sources
                .iter()
                .find(|source| {
                    source.number == Some(*number)
                        && github.as_deref().is_none_or(|repository| {
                            context.may_be_of(&source.source_id, repository)
                        })
                })
                .map_or(Resolution::Keep, |source| Resolution::Layer {
                    number: *number,
                    source_id: source.source_id.clone(),
                })
        }
        LinkTarget::File(link) => resolve_file(reader, context, link),
    }
}

/// A GitHub permalink's ref and path, split at the longest prefix that names a revision.
fn split_github_ref(sources: &[CiteSource], rest: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = rest.split('/').collect();
    (1..parts.len()).rev().find_map(|cut| {
        let reference = parts[..cut].join("/");
        let known = by_revision(sources, &reference, None).is_some()
            || reference.eq_ignore_ascii_case("head");
        known.then(|| (reference, parts[cut..].join("/")))
    })
}

/// For a GitHub permalink of a known repository, its ref and path split into `link`.
fn split_permalink(
    sources: &[CiteSource],
    context: &LinkContext,
    link: &mut FileLink,
) -> Result<(), Box<Resolution>> {
    let Some(repository) = link.github.clone() else {
        return Ok(());
    };
    if !context.knows_repository(&repository) {
        return Err(Box::new(Resolution::Keep));
    }
    let Some((reference, path)) = split_github_ref(sources, &link.path) else {
        let first = link.path.split('/').next().unwrap_or_default();
        return Err(boxed(
            LINK_UNKNOWN_REF,
            format!(
                "{first} is not a revision this review is pinned to; link a pinned head ({})",
                sources.iter().map(label).collect::<Vec<_>>().join(", ")
            ),
        ));
    };
    link.path = path;
    if !reference.eq_ignore_ascii_case("head") {
        link.revision = Some(reference);
    }
    Ok(())
}

/// The source a link's revision or layer names, if any, and the side it reads.
fn named_source<'s>(
    sources: &'s [CiteSource],
    link: &FileLink,
) -> Result<(Option<&'s CiteSource>, ReviewLineSide), Box<Resolution>> {
    let mut side = link.side.unwrap_or(ReviewLineSide::New);
    let mut chosen = None;
    if let Some(revision) = link.revision.as_deref() {
        let Some((source, revision_side)) = by_revision(sources, revision, link.side) else {
            return Err(boxed(
                LINK_UNKNOWN_REVISION,
                format!(
                    "{revision} is not a revision this review is pinned to; link a pinned head \
                     ({}), @base or @head",
                    sources.iter().map(label).collect::<Vec<_>>().join(", ")
                ),
            ));
        };
        chosen = Some(source);
        side = revision_side;
    }
    if let Some(layer) = link.layer.as_deref() {
        let Some(source) = sources.iter().find(|source| names(source, layer)) else {
            return Err(boxed(
                LINK_UNKNOWN_LAYER,
                format!(
                    "the review has no layer or source {layer}; name one of: {}",
                    sources.iter().map(label).collect::<Vec<_>>().join(", ")
                ),
            ));
        };
        chosen = Some(source);
    }
    Ok((chosen, side))
}

/// Complete `link`'s path to the unique changed file it is a suffix of, when the path is in
/// neither the review's diffs nor the repository at `revision`. Returns the path as written
/// when it was completed.
fn complete_path(
    reader: &dyn CitationReader,
    diffs: &[(&CiteSource, Vec<DiffFile>)],
    revision: &RevisionRef,
    link: &mut FileLink,
) -> Result<Option<String>, Box<Resolution>> {
    if diffs.iter().any(|(_, files)| in_diff(files, &link.path))
        // A file that cannot be read exists.
        || matches!(reader.file(revision, &link.path), Ok(Some(_)) | Err(_))
    {
        return Ok(None);
    }
    let suffix = format!("/{}", link.path);
    let candidates: BTreeSet<&str> = diffs
        .iter()
        .flat_map(|(_, files)| files.iter())
        .flat_map(|file| std::iter::once(file.path.as_str()).chain(file.old_path.as_deref()))
        .filter(|path| path.ends_with(&suffix))
        .collect();
    match candidates.len() {
        0 if !link.is_explicit() => Err(Box::new(Resolution::Keep)),
        0 if link.lines.is_none() => Err(boxed(
            LINK_PATH_NOT_FOUND,
            format!(
                "{} does not exist at the linked revision; link a path of the review",
                link.path
            ),
        )),
        // A range of a missing file is still checked, so the check says where it is not.
        0 => Ok(None),
        1 => {
            let written = link.path.clone();
            candidates
                .into_iter()
                .next()
                .unwrap_or_default()
                .clone_into(&mut link.path);
            Ok(Some(written))
        }
        _ => Err(boxed(
            LINK_AMBIGUOUS_PATH,
            format!(
                "{} matches several changed files; link one of: {}",
                link.path,
                candidates.into_iter().collect::<Vec<_>>().join(", ")
            ),
        )),
    }
}

fn resolve_file(reader: &dyn CitationReader, context: &LinkContext, link: &FileLink) -> Resolution {
    let sources = reader.sources();
    let Some(primary) = sources.first() else {
        return Resolution::Keep;
    };
    let explicit = link.is_explicit();
    let keep_or = |resolution: Resolution| {
        if explicit || matches!(resolution, Resolution::Keep) {
            resolution
        } else {
            Resolution::Keep
        }
    };
    let mut link = link.clone();
    if let Err(resolution) = split_permalink(sources, context, &mut link) {
        return *resolution;
    }
    let (chosen, side) = match named_source(sources, &link) {
        Ok(found) => found,
        Err(resolution) => return keep_or(*resolution),
    };
    let diffs: Vec<(&CiteSource, Vec<DiffFile>)> = sources
        .iter()
        .map(|source| {
            (
                source,
                reader.diff_files(&source.source_id).unwrap_or_default(),
            )
        })
        .collect();
    let revision = chosen.unwrap_or(primary).revision(side);
    let completed_from = match complete_path(reader, &diffs, revision, &mut link) {
        Ok(completed) => completed,
        Err(resolution) => return keep_or(*resolution),
    };
    let source = chosen.or_else(|| {
        let changing: Vec<&CiteSource> = diffs
            .iter()
            .filter(|(_, files)| in_diff(files, &link.path))
            .map(|(source, _)| *source)
            .collect();
        match side {
            ReviewLineSide::New => changing.last().copied(),
            ReviewLineSide::Old => changing.first().copied(),
        }
    });
    let source_id = source.unwrap_or(primary).source_id.clone();
    let Some((start_line, end_line)) = link.lines else {
        return Resolution::File {
            source_id,
            path: link.path,
            side,
            completed_from,
        };
    };
    Resolution::Cite {
        request: CitationRequest {
            source: Some(source_id),
            layer: None,
            path: link.path,
            side,
            start_line,
            end_line,
            quote: None,
            symbol: None,
            relation_hint: None,
        },
        completed_from,
    }
}

#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod tests;
