//! Loading what `bcode open` shows: a file, a URL or stdin, and the subresources the source
//! policy allows.
//!
//! * The document itself is always loaded: the user named it. A URL may be plain `http`.
//! * Subresources on the page's own origin (a URL's origin) are fetched without asking unless
//!   `[page.sources]` denies them; others follow it: allowed ones are fetched, denied ones
//!   never, and the rest are asked about (interactive mode) or skipped (print mode). Plain-HTTP
//!   ones are skipped unless [`Transport`] admits them. What a fetched stylesheet references on
//!   its own origin is fetched with it, without asking, unless denied. A redirect to another
//!   `https` URL is followed unless `[page.sources]` denies that URL. Fetched
//!   subresources are inlined into the document, so the engine needs no network for them.
//! * Files next to an opened file (relative references) are read from its directory, never
//!   outside it.
//! * Runtime requests (`fetch()`, `XMLHttpRequest`) of a page opened from a URL reach its own
//!   origin when `[page] open_origin_fetch` allows it and `[page.sources]` does not deny it;
//!   nothing else is requested at runtime, though a redirect from that origin to another
//!   `https` URL that is not denied is followed. No cookies are kept.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bcode_page::resources::{
    FetchLimits, Fetcher, ResourceIssue, SourceDecision, SourceRules, Transport,
};
use url::Url;

/// Largest document loaded, in bytes.
pub const MAX_DOCUMENT_BYTES: u64 = 16 * 1024 * 1024;
/// Most bytes read of a file next to a page (a longer one is cut off), and the largest response
/// to a runtime request.
pub const MAX_LOCAL_ASSET_BYTES: u64 = 32 * 1024 * 1024;
/// Time fetching a document from a URL, or one runtime request, may take.
pub const DOCUMENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Engine base of documents opened from a file: relative references resolve under it and are
/// read from the file's directory.
pub const LOCAL_BASE: &str = "bmux-page://local/";
/// Engine base of documents read from stdin.
pub const STDIN_BASE: &str = "bmux-page://stdin/";

/// What to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A file.
    File(PathBuf),
    /// A web page.
    Url(Url),
    /// Standard input.
    Stdin,
}

impl Target {
    /// Parse a command-line argument: `-` is stdin, an `http(s)://` URL is a web page, anything
    /// else a file path.
    #[must_use]
    pub fn parse(argument: &str) -> Self {
        if argument == "-" {
            return Self::Stdin;
        }
        let lower = argument.to_ascii_lowercase();
        if (lower.starts_with("http://") || lower.starts_with("https://"))
            && let Ok(url) = Url::parse(argument)
        {
            return Self::Url(url);
        }
        Self::File(PathBuf::from(argument))
    }

    /// How the target is named to the user.
    #[must_use]
    pub fn display(&self) -> String {
        match self {
            Self::File(path) => path.display().to_string(),
            Self::Url(url) => url.to_string(),
            Self::Stdin => "stdin".to_owned(),
        }
    }
}

/// Where a document's relative references and runtime requests go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// A web page at this URL.
    Web(Url),
    /// A file in this (canonical) directory.
    Directory(PathBuf),
    /// Stdin: no relative references.
    Detached,
}

/// A fetched document before its subresources are decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// What was opened (a URL after redirects).
    pub target: Target,
    /// The document.
    pub html: String,
    /// Its origin.
    pub origin: Origin,
}

impl Fetched {
    /// The URL relative references resolve against when they are network resources.
    #[must_use]
    pub const fn page_url(&self) -> Option<&Url> {
        match &self.origin {
            Origin::Web(url) => Some(url),
            Origin::Directory(_) | Origin::Detached => None,
        }
    }

    /// The engine base URL.
    #[must_use]
    pub fn base(&self) -> String {
        match &self.origin {
            Origin::Web(url) => url.to_string(),
            Origin::Directory(_) => LOCAL_BASE.to_owned(),
            Origin::Detached => STDIN_BASE.to_owned(),
        }
    }

    /// The transport subresources are fetched over: `https`, plus the page's own origin when
    /// it was opened over plain HTTP, and what [`Transport::from_environment`] admits.
    #[must_use]
    pub fn transport(&self) -> Transport {
        let mut transport = Transport::from_environment();
        if let Some(url) = self.page_url()
            && url.scheme() == "http"
        {
            transport.http_origin = Some(url.origin());
        }
        transport
    }
}

fn read_bounded(reader: &mut impl io::Read, label: &str) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io::Error::new(error.kind(), format!("cannot read {label}: {error}")))?;
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} is larger than {MAX_DOCUMENT_BYTES} bytes"),
        ));
    }
    Ok(bytes)
}

/// The document of a response: HTML as is, plain text in a `<pre>`.
fn document_text(bytes: &[u8], content_type: Option<&str>) -> String {
    let text = String::from_utf8_lossy(bytes).into_owned();
    let essence = content_type
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase());
    match essence.as_deref() {
        Some("text/plain" | "text/markdown" | "application/json") => {
            let mut out = String::from("<pre>");
            for ch in text.chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    ch => out.push(ch),
                }
            }
            out.push_str("</pre>");
            out
        }
        _ => text,
    }
}

/// Load the document of `target`.
///
/// # Errors
///
/// Returns an error when the file or stdin cannot be read, the URL cannot be fetched, or the
/// document exceeds [`MAX_DOCUMENT_BYTES`].
pub fn fetch_document(target: &Target, fetcher: &dyn Fetcher) -> io::Result<Fetched> {
    match target {
        Target::File(path) => {
            let mut file = std::fs::File::open(path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot open `{}`: {error}", path.display()),
                )
            })?;
            let bytes = read_bounded(&mut file, &format!("`{}`", path.display()))?;
            let canonical = path.canonicalize()?;
            let directory = canonical
                .parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
            Ok(Fetched {
                target: Target::File(canonical),
                html: String::from_utf8_lossy(&bytes).into_owned(),
                origin: Origin::Directory(directory),
            })
        }
        Target::Stdin => Ok(Fetched {
            target: Target::Stdin,
            html: String::from_utf8_lossy(&read_bounded(&mut io::stdin().lock(), "stdin")?)
                .into_owned(),
            origin: Origin::Detached,
        }),
        Target::Url(url) => {
            // The URL the user opened is always allowed, plain HTTP included.
            let mut transport = Transport::from_environment();
            if url.scheme() == "http" {
                transport.http_origin = Some(url.origin());
            }
            let response = fetcher
                .fetch(url, &transport, MAX_DOCUMENT_BYTES, DOCUMENT_TIMEOUT)
                .map_err(|reason| io::Error::other(format!("cannot open {url}: {reason}")))?;
            Ok(Fetched {
                target: Target::Url(response.url.clone()),
                html: document_text(&response.bytes, response.content_type.as_deref()),
                origin: Origin::Web(response.url),
            })
        }
    }
}

/// The subresources of a document sorted by the source policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Fetched without asking (the page's own origin, or allowed by `[page.sources]`).
    pub allowed: Vec<String>,
    /// To be asked about.
    pub asked: Vec<String>,
    /// Not fetched, with the reason.
    pub skipped: Vec<ResourceIssue>,
}

/// Sort the subresources of `fetched` by the page's origin and `rules`.
#[must_use]
pub fn plan(fetched: &Fetched, rules: &SourceRules) -> Plan {
    let page_url = fetched.page_url();
    let transport = fetched.transport();
    let mut plan = Plan::default();
    for resource in bcode_page::resources::discover(&fetched.html, page_url) {
        let url = resource.url.to_string();
        if let Err(reason) = transport.admits(&resource.url) {
            plan.skipped.push(ResourceIssue { url, reason });
            continue;
        }
        let own = page_url.is_some_and(|page| page.origin() == resource.url.origin());
        match (own, rules.decide(&resource.url)) {
            (_, SourceDecision::Deny) => plan.skipped.push(ResourceIssue {
                url,
                reason: "denied by [page] sources".to_owned(),
            }),
            (true, _) | (false, SourceDecision::Allow) => plan.allowed.push(url),
            (false, SourceDecision::Ask) => plan.asked.push(url),
        }
    }
    plan
}

/// A document ready for the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    /// What was opened.
    pub target: Target,
    /// The document with fetched subresources inlined.
    pub html: String,
    /// Its origin.
    pub origin: Origin,
    /// Its engine base URL.
    pub base: String,
    /// Subresources that were not fetched, and why.
    pub issues: Vec<ResourceIssue>,
    /// How many subresources were fetched, not counting what stylesheets reference.
    pub fetched: usize,
}

impl Loaded {
    /// The document's title, or how its target is named.
    #[must_use]
    pub fn title(&self) -> String {
        bcode_page::html::document_text(&self.html)
            .title
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| self.target.display())
    }
}

/// Fetch the allowed subresources of `page` (and the asked ones when `allow_asked`) and
/// inline them into the document. `limits` bounds the fetching.
#[must_use]
pub fn finish(
    page: Fetched,
    plan: Plan,
    allow_asked: bool,
    rules: &SourceRules,
    fetcher: &dyn Fetcher,
    limits: FetchLimits,
) -> Loaded {
    let mut issues = plan.skipped;
    let mut approved: BTreeSet<String> = plan.allowed.into_iter().collect();
    if allow_asked {
        approved.extend(plan.asked);
    } else {
        issues.extend(plan.asked.into_iter().map(|url| ResourceIssue {
            url,
            reason: "[page] sources asks before fetching it".to_owned(),
        }));
    }
    let base = page.base();
    let localized = bcode_page::resources::localize(
        &page.html,
        page.page_url(),
        &approved,
        rules,
        &page.transport(),
        fetcher,
        limits,
    );
    issues.extend(localized.issues);
    let assets: BTreeMap<String, (String, Vec<u8>)> = localized
        .assets
        .into_iter()
        .map(|asset| (asset.path, (asset.content_type, asset.bytes)))
        .collect();
    Loaded {
        target: page.target,
        html: bcode_page::self_contained_html(&localized.html, &assets),
        origin: page.origin,
        base,
        issues,
        fetched: localized.fetched.len(),
    }
}

/// A file under `directory` named by a page-relative path, when it stays inside it.
///
/// `directory` must be canonical. `None` also when nothing exists at the path.
#[must_use]
pub fn local_file(directory: &Path, relative: &str) -> Option<PathBuf> {
    let relative = relative.trim_start_matches('/');
    if relative
        .split('/')
        .any(|part| part == ".." || part.contains('\\'))
    {
        return None;
    }
    let path = directory.join(relative).canonicalize().ok()?;
    path.starts_with(directory).then_some(path)
}

/// The engine's resolver for a document: files next to an opened file, and runtime requests
/// to a web page's own origin when `origin_fetch` allows them and `rules` do not deny them.
#[must_use]
pub fn resolver(
    origin: &Origin,
    origin_fetch: bool,
    rules: &SourceRules,
    fetcher: Arc<dyn Fetcher + Send + Sync>,
) -> Arc<dyn bmux_html::AssetResolver> {
    match origin.clone() {
        Origin::Directory(directory) => Arc::new(move |request: &bmux_html::AssetRequest| {
            let path = local_file(&directory, request.relative_path.as_deref()?)?;
            let mut file = std::fs::File::open(path).ok()?;
            let mut bytes = Vec::new();
            (&mut file)
                .take(MAX_LOCAL_ASSET_BYTES)
                .read_to_end(&mut bytes)
                .ok()?;
            Some(bytes)
        }),
        Origin::Web(page) if origin_fetch => {
            let sourced = Transport::from_environment().with_sources(rules);
            Arc::new(move |request: &bmux_html::AssetRequest| {
                let url = Url::parse(&request.url).ok()?;
                if url.origin() != page.origin() {
                    return None;
                }
                let mut transport = sourced.clone();
                if url.scheme() == "http" {
                    transport.http_origin = Some(url.origin());
                }
                fetcher
                    .fetch(&url, &transport, MAX_LOCAL_ASSET_BYTES, DOCUMENT_TIMEOUT)
                    .ok()
                    .map(|fetched| fetched.bytes)
            })
        }
        Origin::Web(_) | Origin::Detached => Arc::new(bmux_html::NoAssets),
    }
}

/// The engine network policy of a document: its own host when it was opened from a URL and
/// `origin_fetch` allows runtime requests, nothing otherwise.
#[must_use]
pub fn network_policy(origin: &Origin, origin_fetch: bool) -> bmux_html::models::NetworkPolicy {
    match origin {
        Origin::Web(url) if origin_fetch => {
            url.host_str()
                .map_or(bmux_html::models::NetworkPolicy::Deny, |host| {
                    bmux_html::models::NetworkPolicy::Allow {
                        hosts: BTreeSet::from([host.to_owned()]),
                    }
                })
        }
        Origin::Web(_) | Origin::Directory(_) | Origin::Detached => {
            bmux_html::models::NetworkPolicy::Deny
        }
    }
}

/// Where activating `href` in a document of `origin` goes: another target to open, or `None`
/// for references this viewer does not follow, relative ones included.
#[must_use]
pub fn link_target(origin: &Origin, href: &str) -> Option<Target> {
    let url = Url::parse(href).ok()?;
    match url.scheme() {
        "http" | "https" => Some(Target::Url(url)),
        "bmux-page" if url.host_str() == Some("local") => match origin {
            Origin::Directory(directory) => {
                let path = percent_decode(url.path());
                let relative = path.trim_start_matches('/');
                let joined = directory.join(relative);
                (!relative.split('/').any(|part| part == "..")).then_some(Target::File(joined))
            }
            Origin::Web(_) | Origin::Detached => None,
        },
        _ => None,
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(byte) = bytes
                .get(index + 1..index + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse_stdin_urls_and_paths() {
        assert_eq!(Target::parse("-"), Target::Stdin);
        assert!(matches!(
            Target::parse("https://example.com/a"),
            Target::Url(_)
        ));
        assert!(matches!(
            Target::parse("HTTP://example.com/a"),
            Target::Url(_)
        ));
        assert_eq!(
            Target::parse("docs/index.html"),
            Target::File(PathBuf::from("docs/index.html"))
        );
    }

    #[test]
    fn own_origin_resources_are_fetched_and_others_follow_the_source_policy() {
        let fetched = Fetched {
            target: Target::Stdin,
            html: r#"<img src="/a.png"><img src="https://cdn.example/b.png"><img src="https://ask.example/c.png"><img src="https://no.example/d.png"><img src="http://plain.example/e.png">"#.to_owned(),
            origin: Origin::Web(Url::parse("https://site.example/docs/").unwrap()),
        };
        let rules = SourceRules {
            allow: vec!["cdn.example".to_owned()],
            ask: Vec::new(),
            deny: vec!["no.example".to_owned()],
        };
        let plan = plan(&fetched, &rules);
        assert_eq!(
            plan.allowed,
            ["https://site.example/a.png", "https://cdn.example/b.png"]
        );
        assert_eq!(plan.asked, ["https://ask.example/c.png"]);
        assert_eq!(
            plan.skipped
                .iter()
                .map(|issue| issue.url.as_str())
                .collect::<Vec<_>>(),
            ["https://no.example/d.png", "http://plain.example/e.png"]
        );
    }

    /// Answers every request with a script of this size.
    struct Script(usize);

    impl Fetcher for Script {
        fn fetch(
            &self,
            url: &Url,
            transport: &Transport,
            max_bytes: u64,
            _timeout: Duration,
        ) -> Result<bcode_page::resources::Fetched, String> {
            transport.admits(url)?;
            if self.0 as u64 > max_bytes {
                return Err(format!("it is larger than {max_bytes} bytes"));
            }
            Ok(bcode_page::resources::Fetched {
                bytes: vec![b';'; self.0],
                content_type: Some("text/javascript".to_owned()),
                url: url.clone(),
            })
        }
    }

    #[test]
    fn the_configured_library_size_bounds_fetched_scripts() {
        let load = |library_mb| {
            let mut config = bcode_config::PageConfig::default();
            config.limits.library_mb = library_mb;
            let fetched = Fetched {
                target: Target::Stdin,
                html: r#"<script src="/lib.js"></script>"#.to_owned(),
                origin: Origin::Web(Url::parse("https://site.example/").unwrap()),
            };
            let rules = SourceRules::default();
            let plan = plan(&fetched, &rules);
            finish(
                fetched,
                plan,
                false,
                &rules,
                &Script(3 * 1024 * 1024 / 2),
                crate::render::EngineSettings::of(&config).fetch,
            )
        };
        let small = load(1);
        assert_eq!((small.fetched, small.issues.len()), (0, 1));
        let large = load(2);
        assert_eq!((large.fetched, large.issues.len()), (1, 0));
    }

    #[test]
    fn runtime_requests_keep_to_the_denied_sources() {
        let rules = SourceRules {
            deny: vec!["https://site.example/private.json".to_owned()],
            ..SourceRules::default()
        };
        let page = Origin::Web(Url::parse("https://site.example/").unwrap());
        let resolver = resolver(&page, true, &rules, Arc::new(Script(1)));
        let request = |url: &str| {
            resolver.resolve(&bmux_html::AssetRequest {
                url: url.to_owned(),
                relative_path: None,
                network: true,
            })
        };
        assert!(request("https://site.example/data.json").is_some());
        assert!(request("https://site.example/private.json").is_none());
    }

    #[test]
    fn local_files_stay_inside_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("a.png"), b"x").unwrap();
        assert_eq!(local_file(&root, "a.png"), Some(root.join("a.png")));
        assert_eq!(local_file(&root, "/a.png"), Some(root.join("a.png")));
        assert_eq!(local_file(&root, "../etc/passwd"), None);
        assert_eq!(local_file(&root, "missing.png"), None);
    }

    #[test]
    fn links_map_to_targets() {
        let dir = PathBuf::from("/tmp/site");
        let origin = Origin::Directory(dir.clone());
        assert_eq!(
            link_target(&origin, "bmux-page://local/sub/other%20page.html"),
            Some(Target::File(dir.join("sub/other page.html")))
        );
        assert_eq!(
            link_target(&origin, "https://example.com/x"),
            Some(Target::Url(Url::parse("https://example.com/x").unwrap()))
        );
        assert_eq!(link_target(&origin, "mailto:a@b.c"), None);
        assert_eq!(link_target(&Origin::Detached, "bmux-page://local/x"), None);
    }
}
