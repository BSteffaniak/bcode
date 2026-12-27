//! External resources of a page: discovery, the source policy, bounded fetching and rewriting
//! to page assets.
//!
//! A page that references scripts, stylesheets, images or media by absolute URL is made
//! self-contained when it is written: the resources the source policy (and the user) allow
//! are fetched once, stored as page assets and the stored HTML points at them, so the page
//! renders the same in the terminal, the browser view and exported files, and keeps working
//! offline.
//!
//! * [`discover`] lists the network resources a document embeds: `<script src>`,
//!   `<link rel=stylesheet|icon href>`, images (`src`, `srcset`, `poster`, SVG `<image href>`),
//!   media sources, and `url()` / `@import` in `<style>` elements and `style` attributes.
//!   Navigation (`<a href>`, forms) is not a resource.
//! * [`SourceRules`] decide whether a URL is fetched, asked about or denied (`[page] sources`);
//!   [`Transport`] admits `https` only (plus explicitly admitted plain-HTTP origins).
//! * [`localize`] fetches the approved resources through a [`Fetcher`] under [`FetchLimits`],
//!   verifies Subresource Integrity, inlines what fetched stylesheets reference (same origin
//!   as the stylesheet, `@import` up to [`MAX_IMPORT_DEPTH`] levels) as `data:` URLs, and
//!   rewrites the document to page-relative asset paths.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Duration;

use base64::Engine as _;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::Tag;
use sha2::Digest as _;
use url::Url;

use crate::html::{
    Decision, UrlKind, Visitor, attribute, classify_url, rewrite, srcset_candidates, srcset_value,
};
use crate::store::AssetInput;

/// Page-relative directory fetched resources are stored under.
pub const EXTERNAL_ASSET_DIR: &str = "ext";
/// Levels of stylesheet `@import` followed below a fetched stylesheet.
pub const MAX_IMPORT_DEPTH: usize = 2;
/// Environment variable that admits plain-HTTP loopback resources in debug builds (tests).
pub const LOOPBACK_HTTP_ENV: &str = "BCODE_PAGE_LOOPBACK_HTTP";

/// What a resource is embedded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceKind {
    /// `<script src>`.
    Script,
    /// `<link rel=stylesheet>` or a stylesheet `@import`.
    Stylesheet,
    /// An image (`<img>`, `srcset`, `poster`, icons, SVG `<image>`).
    Image,
    /// Audio, video or text tracks.
    Media,
    /// Anything a stylesheet references with `url()` (images, fonts).
    Other,
}

/// One network resource a document embeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRef {
    /// Absolute URL, without fragment.
    pub url: Url,
    /// What it is embedded as (the first use, in document order).
    pub kind: ResourceKind,
    /// Its Subresource Integrity metadata (`integrity` attribute), when given.
    pub integrity: Option<String>,
}

/// A resource that was not fetched, and why.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ResourceIssue {
    /// The URL.
    pub url: String,
    /// Why it was not fetched.
    pub reason: String,
}

/// A fetched resource stored with the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedResource {
    /// The URL the document referenced.
    pub url: String,
    /// Page-relative asset path it is stored under.
    pub path: String,
    /// Stored bytes (after inlining what a stylesheet references).
    pub bytes: u64,
    /// Whether the stored copy of an earlier fetch was reused instead of fetching again.
    pub reused: bool,
}

fn strip_fragment(mut url: Url) -> Url {
    url.set_fragment(None);
    url
}

/// Resolve a reference to an absolute network URL: absolute `http(s)` URLs, protocol-relative
/// URLs (`https` without a base) and, with a `base`, relative references.
fn resolve(value: &str, base: Option<&Url>) -> Option<Url> {
    let value = value.trim();
    if value.is_empty() || value.starts_with('#') {
        return None;
    }
    let url = match base {
        Some(base) => base.join(value).ok()?,
        None => match classify_url(value) {
            UrlKind::Absolute { .. } => Url::parse(value).ok()?,
            UrlKind::NetworkPath => Url::parse(&format!("https:{value}")).ok()?,
            UrlKind::Fragment | UrlKind::Relative { .. } => return None,
        },
    };
    matches!(url.scheme(), "http" | "https").then(|| strip_fragment(url))
}

fn link_kind(tag: &Tag) -> Option<ResourceKind> {
    let rel = attribute(tag, "rel")?.to_ascii_lowercase();
    let rels: Vec<&str> = rel.split_ascii_whitespace().collect();
    if rels.contains(&"stylesheet") {
        Some(ResourceKind::Stylesheet)
    } else if rels
        .iter()
        .any(|rel| matches!(*rel, "icon" | "apple-touch-icon"))
    {
        Some(ResourceKind::Image)
    } else {
        None
    }
}

/// The resource kind of `element.attribute` (`srcset` values are candidate lists).
fn resource_kind(element: &str, name: &str, tag: &Tag) -> Option<ResourceKind> {
    match (element, name) {
        ("script", "src") => Some(ResourceKind::Script),
        ("link", "href") => link_kind(tag),
        ("img" | "input", "src") | ("img" | "source", "srcset") | ("video", "poster") => {
            Some(ResourceKind::Image)
        }
        ("image" | "feimage", "href" | "xlink:href") => Some(ResourceKind::Image),
        ("source" | "video" | "audio" | "track", "src") => Some(ResourceKind::Media),
        _ => None,
    }
}

// ---- CSS -----------------------------------------------------------------------------------

/// One URL reference in a stylesheet: the byte range of its token and its value.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CssRef {
    start: usize,
    end: usize,
    value: String,
    import: bool,
}

fn starts_with_ignore_case(bytes: &[u8], at: usize, needle: &[u8]) -> bool {
    bytes
        .get(at..at + needle.len())
        .is_some_and(|slice| slice.eq_ignore_ascii_case(needle))
}

/// Read a quoted CSS string starting at its opening quote; returns its value and the index
/// after the closing quote.
fn css_string(css: &str, at: usize) -> (String, usize) {
    let bytes = css.as_bytes();
    let quote = bytes[at];
    let mut value = String::new();
    let mut index = at + 1;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == quote {
            return (value, index + 1);
        }
        if byte == b'\\' && index + 1 < bytes.len() {
            index += 1;
        }
        let ch = css[index..].chars().next().unwrap_or('\u{fffd}');
        value.push(ch);
        index += ch.len_utf8();
    }
    (value, index)
}

const fn skip_whitespace(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

/// Parse `url(...)` starting at `url(`; returns the value and the index after `)`.
fn css_url_token(css: &str, at: usize) -> Option<(String, usize)> {
    let bytes = css.as_bytes();
    let mut index = skip_whitespace(bytes, at + 4);
    if index < bytes.len() && matches!(bytes[index], b'"' | b'\'') {
        let (value, after) = css_string(css, index);
        index = skip_whitespace(bytes, after);
        return (bytes.get(index) == Some(&b')')).then_some((value, index + 1));
    }
    let close = css[index..].find(')')? + index;
    Some((css[index..close].trim().to_owned(), close + 1))
}

/// The URL references of a stylesheet (`url(...)` and `@import "..."`), skipping comments.
fn css_refs(css: &str) -> Vec<CssRef> {
    let bytes = css.as_bytes();
    let mut refs = Vec::new();
    let mut index = 0;
    let mut import_pending = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index = css[index + 2..]
                .find("*/")
                .map_or(bytes.len(), |end| index + 2 + end + 2);
            continue;
        }
        if matches!(byte, b'"' | b'\'') {
            let (value, after) = css_string(css, index);
            if import_pending {
                refs.push(CssRef {
                    start: index,
                    end: after,
                    value,
                    import: true,
                });
                import_pending = false;
            }
            index = after;
            continue;
        }
        let ident_before = index > 0
            && (bytes[index - 1].is_ascii_alphanumeric()
                || matches!(bytes[index - 1], b'-' | b'_'));
        if !ident_before
            && starts_with_ignore_case(bytes, index, b"url(")
            && let Some((value, after)) = css_url_token(css, index)
        {
            refs.push(CssRef {
                start: index,
                end: after,
                value,
                import: import_pending,
            });
            import_pending = false;
            index = after;
            continue;
        }
        if starts_with_ignore_case(bytes, index, b"@import") {
            import_pending = true;
            index += "@import".len();
            continue;
        }
        if import_pending && !byte.is_ascii_whitespace() {
            import_pending = false;
        }
        index += css[index..].chars().next().map_or(1, char::len_utf8);
    }
    refs
}

fn css_url(value: &str) -> String {
    let mut out = String::from("url(\"");
    for ch in value.chars() {
        match ch {
            '"' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' | '\r' => {}
            ch => out.push(ch),
        }
    }
    out.push_str("\")");
    out
}

/// Visit the network references of a stylesheet, replacing those `replace` maps.
fn rewrite_css(
    css: &str,
    base: Option<&Url>,
    replace: &mut dyn FnMut(Url, bool) -> Option<String>,
) -> Option<String> {
    let mut out = String::with_capacity(css.len());
    let mut last = 0;
    let mut changed = false;
    for reference in css_refs(css) {
        let Some(url) = resolve(&reference.value, base) else {
            continue;
        };
        if let Some(replacement) = replace(url, reference.import) {
            out.push_str(&css[last..reference.start]);
            out.push_str(&css_url(&replacement));
            last = reference.end;
            changed = true;
        }
    }
    changed.then(|| {
        out.push_str(&css[last..]);
        out
    })
}

// ---- HTML ----------------------------------------------------------------------------------

struct ResourceVisitor<'a> {
    base: Option<&'a Url>,
    replacements: &'a BTreeMap<String, String>,
    found: Vec<ResourceRef>,
    seen: BTreeSet<String>,
}

impl ResourceVisitor<'_> {
    fn note(&mut self, url: &Url, kind: ResourceKind, integrity: Option<&str>) -> Option<String> {
        if self.seen.insert(url.as_str().to_owned()) {
            self.found.push(ResourceRef {
                url: url.clone(),
                kind,
                integrity: integrity.map(ToOwned::to_owned),
            });
        }
        self.replacements.get(url.as_str()).cloned()
    }

    fn css(&mut self, css: &str) -> Option<String> {
        let base = self.base;
        rewrite_css(css, base, &mut |url, import| {
            let kind = if import {
                ResourceKind::Stylesheet
            } else {
                ResourceKind::Other
            };
            self.note(&url, kind, None)
        })
    }
}

impl Visitor for ResourceVisitor<'_> {
    fn start_tag(&mut self, tag: &mut Tag) -> Decision {
        let element = tag.name.to_string().to_ascii_lowercase();
        let integrity = attribute(tag, "integrity").map(ToOwned::to_owned);
        let mut rewritten = false;
        let mut updates = Vec::new();
        for (index, attr) in tag.attrs.iter().enumerate() {
            let name = attr.name.local.to_string().to_ascii_lowercase();
            if name == "style" {
                if let Some(css) = self.css(&attr.value) {
                    updates.push((index, css));
                }
                continue;
            }
            let Some(kind) = resource_kind(&element, &name, tag) else {
                continue;
            };
            if name == "srcset" {
                let mut changed = false;
                let candidates = srcset_candidates(&attr.value)
                    .into_iter()
                    .map(|(url, descriptors)| {
                        let replacement = resolve(url, self.base)
                            .and_then(|resolved| self.note(&resolved, kind, None));
                        changed |= replacement.is_some();
                        (replacement.unwrap_or_else(|| url.to_owned()), descriptors)
                    })
                    .collect::<Vec<_>>();
                if changed {
                    updates.push((index, srcset_value(&candidates)));
                }
                continue;
            }
            let Some(url) = resolve(&attr.value, self.base) else {
                continue;
            };
            let integrity = matches!(kind, ResourceKind::Script | ResourceKind::Stylesheet)
                .then_some(integrity.as_deref())
                .flatten();
            if let Some(replacement) = self.note(&url, kind, integrity) {
                updates.push((index, replacement));
                rewritten = true;
            }
        }
        for (index, value) in updates {
            tag.attrs[index].value = StrTendril::from_slice(&value);
        }
        if rewritten {
            // The stored copy was verified when it was fetched; a stylesheet's bytes change
            // when what it references is inlined, so the original integrity no longer holds.
            tag.attrs
                .retain(|attr| !matches!(&*attr.name.local, "integrity" | "crossorigin"));
        }
        Decision::Keep
    }

    fn text(&mut self, element: Option<&str>, text: &str) -> Option<String> {
        (element == Some("style")).then(|| self.css(text)).flatten()
    }
}

/// The network resources `html` embeds, in document order, each URL once.
///
/// Without a `base`, only absolute (and protocol-relative) `http(s)` references are network
/// resources; with one, relative references resolve against it.
#[must_use]
pub fn discover(html: &str, base: Option<&Url>) -> Vec<ResourceRef> {
    let replacements = BTreeMap::new();
    let mut visitor = ResourceVisitor {
        base,
        replacements: &replacements,
        found: Vec::new(),
        seen: BTreeSet::new(),
    };
    let _ = rewrite(html, &mut visitor);
    visitor.found
}

/// `html` with the resources in `replacements` (absolute URL → new reference) rewritten.
/// Elements whose `src`, `href` or `poster` is rewritten lose their `integrity` and
/// `crossorigin` attributes.
#[must_use]
pub fn rewrite_resources(
    html: &str,
    base: Option<&Url>,
    replacements: &BTreeMap<String, String>,
) -> String {
    if replacements.is_empty() {
        return html.to_owned();
    }
    let mut visitor = ResourceVisitor {
        base,
        replacements,
        found: Vec::new(),
        seen: BTreeSet::new(),
    };
    rewrite(html, &mut visitor)
}

// ---- Policy --------------------------------------------------------------------------------

/// What the source policy says about one URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceDecision {
    /// Fetched without asking.
    Allow,
    /// Fetched only after the user approves.
    Ask,
    /// Never fetched.
    Deny,
}

/// The source policy (`[page] sources`).
///
/// Entries are hosts (`cdn.jsdelivr.net`, `*.example.com` for subdomains, `host:port` for a
/// port other than the scheme's default) or exact URLs. An exact URL entry outranks a host
/// entry; at
/// the same rank `deny` outranks `ask`, which outranks `allow`. Unlisted URLs are asked about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceRules {
    /// Fetched without asking.
    pub allow: Vec<String>,
    /// Asked about.
    pub ask: Vec<String>,
    /// Never fetched.
    pub deny: Vec<String>,
}

/// Why a URL that [`SourceRules`] deny is not fetched.
pub const DENIED_BY_SOURCES: &str = "denied by [page] sources";

fn is_url_entry(entry: &str) -> bool {
    entry.contains("://")
}

fn url_entry_matches(entry: &str, url: &Url) -> bool {
    Url::parse(entry.trim()).is_ok_and(|entry| strip_fragment(entry) == *url)
}

fn host_entry_matches(entry: &str, url: &Url) -> bool {
    let entry = entry.trim().trim_end_matches('.').to_ascii_lowercase();
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let host_port = url
        .port()
        .map_or_else(|| host.clone(), |port| format!("{host}:{port}"));
    if let Some(suffix) = entry.strip_prefix("*.") {
        return host.ends_with(&format!(".{suffix}"));
    }
    entry == host || entry == host_port
}

impl SourceRules {
    /// The decision for `url`.
    #[must_use]
    pub fn decide(&self, url: &Url) -> SourceDecision {
        let url = strip_fragment(url.clone());
        let lists = [
            (&self.deny, SourceDecision::Deny),
            (&self.ask, SourceDecision::Ask),
            (&self.allow, SourceDecision::Allow),
        ];
        for (list, decision) in lists {
            if list
                .iter()
                .any(|entry| is_url_entry(entry) && url_entry_matches(entry, &url))
            {
                return decision;
            }
        }
        for (list, decision) in lists {
            if list
                .iter()
                .any(|entry| !is_url_entry(entry) && host_entry_matches(entry, &url))
            {
                return decision;
            }
        }
        SourceDecision::Ask
    }
}

/// Which schemes resources may be fetched over.
///
/// `https`, plus plain HTTP for one admitted origin (the page a user opened directly) and, when
/// `loopback_http` is set, loopback hosts (tests; [`Transport::from_environment`] sets it only in
/// debug builds with [`LOOPBACK_HTTP_ENV`] set to `1`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Transport {
    /// A plain-HTTP origin resources may come from.
    pub http_origin: Option<url::Origin>,
    /// Whether plain HTTP to loopback hosts is admitted.
    pub loopback_http: bool,
    /// Rules whose denials hold for every request, also after a redirect.
    pub sources: SourceRules,
}

impl Transport {
    /// `https` only, plus loopback HTTP when this is a debug build and [`LOOPBACK_HTTP_ENV`] is
    /// `1`.
    #[must_use]
    pub fn from_environment() -> Self {
        Self {
            http_origin: None,
            loopback_http: cfg!(debug_assertions)
                && std::env::var(LOOPBACK_HTTP_ENV).is_ok_and(|value| value == "1"),
            sources: SourceRules::default(),
        }
    }

    /// This transport, which also refuses what `rules` deny.
    #[must_use]
    pub fn with_sources(mut self, rules: &SourceRules) -> Self {
        self.sources = rules.clone();
        self
    }

    /// Whether `url` may be fetched. A fetch asks this for its URL and for every redirect.
    ///
    /// # Errors
    ///
    /// Returns the reason when the scheme or host is not admitted, or [`Self::sources`] deny
    /// the URL.
    pub fn admits(&self, url: &Url) -> Result<(), String> {
        if self.sources.decide(url) == SourceDecision::Deny {
            return Err(DENIED_BY_SOURCES.to_owned());
        }
        match url.scheme() {
            "https" => Ok(()),
            "http" if self.http_origin.as_ref() == Some(&url.origin()) => Ok(()),
            "http" if self.loopback_http && is_loopback(url) => Ok(()),
            _ => Err("only https resources are fetched".to_owned()),
        }
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

// ---- Subresource Integrity -----------------------------------------------------------------

/// Verify `bytes` against Subresource Integrity metadata.
///
/// The metadata lists `sha256-…`, `sha384-…` or `sha512-…` digests, space separated. The strongest algorithm listed decides; any of its digests may match.
/// Metadata with no supported algorithm verifies nothing and passes.
///
/// # Errors
///
/// Returns an error when no digest of the strongest listed algorithm matches.
pub fn verify_integrity(integrity: &str, bytes: &[u8]) -> Result<(), String> {
    let mut by_strength: BTreeMap<u8, Vec<&str>> = BTreeMap::new();
    for token in integrity.split_ascii_whitespace() {
        let token = token.split('?').next().unwrap_or(token);
        let Some((algorithm, digest)) = token.split_once('-') else {
            continue;
        };
        let strength = match algorithm.to_ascii_lowercase().as_str() {
            "sha256" => 1,
            "sha384" => 2,
            "sha512" => 3,
            _ => continue,
        };
        by_strength.entry(strength).or_default().push(digest);
    }
    let Some((strength, digests)) = by_strength.into_iter().next_back() else {
        return Ok(());
    };
    let actual = base64::engine::general_purpose::STANDARD.encode(match strength {
        1 => sha2::Sha256::digest(bytes).to_vec(),
        2 => sha2::Sha384::digest(bytes).to_vec(),
        _ => sha2::Sha512::digest(bytes).to_vec(),
    });
    if digests.contains(&actual.as_str()) {
        Ok(())
    } else {
        Err("its integrity hash does not match the fetched bytes".to_owned())
    }
}

// ---- Fetching ------------------------------------------------------------------------------

/// Bounds of fetching one page's resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchLimits {
    /// Largest single resource other than a script or stylesheet the document references, in
    /// bytes. Also bounds everything a fetched stylesheet references, `@import`s included.
    pub max_resource_bytes: u64,
    /// Largest script or stylesheet (a library) the document references, in bytes
    /// (`[page.limits] library_mb`).
    pub max_library_bytes: u64,
    /// Most bytes fetched for one page.
    pub max_page_bytes: u64,
    /// Most resources fetched for one page (including what stylesheets reference; failed
    /// requests count too).
    pub max_resources: usize,
    /// Time one request may take.
    pub timeout: Duration,
}

impl FetchLimits {
    /// The default bounds with libraries capped at `library_mb` MiB (`[page.limits]
    /// library_mb`), never above what the page store keeps of one asset.
    #[must_use]
    pub fn with_library_mb(library_mb: u32) -> Self {
        Self {
            max_library_bytes: (u64::from(library_mb) * 1024 * 1024)
                .min(crate::store::MAX_ASSET_BYTES as u64),
            ..Self::default()
        }
    }
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            max_resource_bytes: 6 * 1024 * 1024,
            max_library_bytes: crate::DEFAULT_MAX_LIBRARY_BYTES,
            max_page_bytes: 32 * 1024 * 1024,
            max_resources: 24,
            timeout: Duration::from_secs(20),
        }
    }
}

/// A fetched response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// Body bytes.
    pub bytes: Vec<u8>,
    /// `Content-Type` header, when sent.
    pub content_type: Option<String>,
    /// The URL that answered (after redirects).
    pub url: Url,
}

/// Fetches one URL: a `GET` without cookies or credentials, bounded in size and time.
pub trait Fetcher {
    /// Fetch `url`, failing when the body exceeds `max_bytes` or the request `timeout`.
    ///
    /// # Errors
    ///
    /// Returns a short reason when the request fails, answers with an error status, redirects
    /// to a URL `transport` does not admit, or exceeds a bound.
    fn fetch(
        &self,
        url: &Url,
        transport: &Transport,
        max_bytes: u64,
        timeout: Duration,
    ) -> Result<Fetched, String>;
}

/// Resources the page's owner fetched before, by URL.
///
/// They are as they were stored (a fetched stylesheet with what it references inlined).
/// [`localize_with`] reuses them instead of fetching the URL again, so a library many pages
/// use is fetched and stored once.
pub trait KnownResources {
    /// The stored form of `url` (media type and bytes), when it was fetched before.
    fn known(&self, url: &Url) -> Option<(String, Vec<u8>)>;
}

/// No resource was fetched before.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoKnownResources;

impl KnownResources for NoKnownResources {
    fn known(&self, _url: &Url) -> Option<(String, Vec<u8>)> {
        None
    }
}

/// The outcome of [`localize`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Localized {
    /// The document with fetched resources pointing at their assets.
    pub html: String,
    /// The fetched resources as page assets.
    pub assets: Vec<AssetInput>,
    /// What was fetched.
    pub fetched: Vec<FetchedResource>,
    /// What was not fetched, and why. The document's unapproved URLs are not listed.
    pub issues: Vec<ResourceIssue>,
}

/// One page's fetching state: the budget left and what was fetched.
struct Session<'a> {
    fetcher: &'a dyn Fetcher,
    transport: Transport,
    limits: FetchLimits,
    bytes: u64,
    requests: usize,
    issues: Vec<ResourceIssue>,
}

impl Session<'_> {
    fn issue(&mut self, url: &Url, reason: impl Into<String>) {
        self.issues.push(ResourceIssue {
            url: url.to_string(),
            reason: reason.into(),
        });
    }

    fn fetch(&mut self, url: &Url, integrity: Option<&str>) -> Option<Fetched> {
        let max = self.limits.max_resource_bytes;
        self.fetch_within(url, integrity, max)
    }

    fn fetch_within(&mut self, url: &Url, integrity: Option<&str>, max: u64) -> Option<Fetched> {
        if self.requests >= self.limits.max_resources {
            self.issue(
                url,
                format!(
                    "a page fetches at most {} resources",
                    self.limits.max_resources
                ),
            );
            return None;
        }
        if let Err(reason) = self.transport.admits(url) {
            self.issue(url, reason);
            return None;
        }
        let budget = self
            .limits
            .max_page_bytes
            .saturating_sub(self.bytes)
            .min(max);
        if budget == 0 {
            self.issue(
                url,
                format!(
                    "the page's resources exceed {} bytes",
                    self.limits.max_page_bytes
                ),
            );
            return None;
        }
        self.requests += 1;
        let fetched = match self
            .fetcher
            .fetch(url, &self.transport, budget, self.limits.timeout)
        {
            Ok(fetched) => fetched,
            Err(reason) => {
                self.issue(url, reason);
                return None;
            }
        };
        if let Some(integrity) = integrity
            && let Err(reason) = verify_integrity(integrity, &fetched.bytes)
        {
            self.issue(url, reason);
            return None;
        }
        self.bytes += fetched.bytes.len() as u64;
        Some(fetched)
    }

    /// A fetched stylesheet with what it references (same origin as the stylesheet) inlined
    /// as `data:` URLs, following `@import` down to `depth` more levels.
    fn stylesheet(&mut self, fetched: &Fetched, depth: usize) -> Vec<u8> {
        let css = String::from_utf8_lossy(&fetched.bytes).into_owned();
        let origin = fetched.url.origin();
        let mut cache: BTreeMap<String, Option<String>> = BTreeMap::new();
        let rewritten = rewrite_css(&css, Some(&fetched.url), &mut |url, import| {
            if let Some(cached) = cache.get(url.as_str()) {
                return cached.clone();
            }
            let data = if url.origin() != origin {
                self.issue(
                    &url,
                    "a stylesheet's resource on another host than the stylesheet is not fetched",
                );
                None
            } else if self.transport.sources.decide(&url) == SourceDecision::Deny {
                self.issue(&url, DENIED_BY_SOURCES);
                None
            } else if import && depth == 0 {
                self.issue(
                    &url,
                    format!("stylesheet imports nest at most {MAX_IMPORT_DEPTH} levels"),
                );
                None
            } else {
                self.fetch(&url, None).map(|nested| {
                    let content_type =
                        content_type(nested.content_type.as_deref(), &nested.url, import);
                    let bytes = if import {
                        self.stylesheet(&nested, depth.saturating_sub(1))
                    } else {
                        nested.bytes
                    };
                    data_url(&content_type, &bytes)
                })
            };
            cache.insert(url.as_str().to_owned(), data.clone());
            data
        });
        rewritten.map_or_else(|| fetched.bytes.clone(), String::into_bytes)
    }
}

fn data_url(content_type: &str, bytes: &[u8]) -> String {
    format!(
        "data:{content_type};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// The media type a resource is stored with: the response's `Content-Type` essence when it is
/// a plain media type, else one guessed from the URL's extension and what it is used as.
fn content_type(header: Option<&str>, url: &Url, stylesheet: bool) -> String {
    let essence = header
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| {
            value.contains('/')
                && value.len() <= 100
                && value != "application/octet-stream"
                && value != "text/plain"
                && value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'+' | b'-' | b'.')
                })
        });
    if let Some(essence) = essence {
        return essence;
    }
    if stylesheet {
        return "text/css".to_owned();
    }
    let extension = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .and_then(|name| name.rsplit_once('.'))
        .map_or_default(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_str() {
        "js" | "mjs" | "cjs" => "text/javascript",
        "css" => "text/css",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "json" => "application/json",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "vtt" => "text/vtt",
        _ => "application/octet-stream",
    }
    .to_owned()
}

/// The page-relative asset path of a fetched URL: [`EXTERNAL_ASSET_DIR`], a short hash of the
/// URL and its file name.
#[must_use]
pub fn asset_path(url: &Url) -> String {
    let name = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .filter(|name| !name.is_empty())
        .unwrap_or("resource");
    let mut safe: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if safe.starts_with('.') {
        safe.insert(0, '_');
    }
    let hash = crate::sha256_hex(url.as_str().as_bytes());
    let mut path = String::new();
    let _ = write!(path, "{EXTERNAL_ASSET_DIR}/{}-{safe}", &hash[..12]);
    path
}

/// Fetch the resources of `html` whose URLs are in `approved`, return them as assets and
/// rewrite the document to them.
///
/// Resources are fetched in document order within `limits`; one that fails, exceeds a bound
/// or does not match its `integrity` is reported in [`Localized::issues`] and stays as it was.
/// What fetched stylesheets reference is inlined into them when it is on the stylesheet's
/// origin and `rules` do not deny it.
///
/// `approved` is matched against [`ResourceRef::url`] as [`discover`] returns it. What `rules`
/// deny is not fetched even when it is approved, or when another URL redirects to it.
#[must_use]
pub fn localize(
    html: &str,
    base: Option<&Url>,
    approved: &BTreeSet<String>,
    rules: &SourceRules,
    transport: &Transport,
    fetcher: &dyn Fetcher,
    limits: FetchLimits,
) -> Localized {
    localize_with(
        html,
        base,
        approved,
        rules,
        transport,
        fetcher,
        limits,
        &NoKnownResources,
    )
}

/// [`localize`], reusing what `known` stored before instead of fetching it again.
///
/// A known resource is reused only when the element's `integrity` (if any) matches the
/// stored bytes; otherwise it is fetched like any other. Scripts and stylesheets may be as
/// large as [`FetchLimits::max_library_bytes`], other resources
/// [`FetchLimits::max_resource_bytes`].
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "the fetching context of one page, passed as given"
)]
pub fn localize_with(
    html: &str,
    base: Option<&Url>,
    approved: &BTreeSet<String>,
    rules: &SourceRules,
    transport: &Transport,
    fetcher: &dyn Fetcher,
    limits: FetchLimits,
    known: &dyn KnownResources,
) -> Localized {
    let mut session = Session {
        fetcher,
        transport: transport.clone().with_sources(rules),
        limits,
        bytes: 0,
        requests: 0,
        issues: Vec::new(),
    };
    let mut replacements = BTreeMap::new();
    let mut assets = Vec::new();
    let mut fetched_resources = Vec::new();
    for resource in discover(html, base) {
        if !approved.contains(resource.url.as_str()) {
            continue;
        }
        let stylesheet = resource.kind == ResourceKind::Stylesheet;
        let library = matches!(
            resource.kind,
            ResourceKind::Script | ResourceKind::Stylesheet
        );
        let reused = known.known(&resource.url).filter(|(_, bytes)| {
            resource
                .integrity
                .as_deref()
                .is_none_or(|integrity| verify_integrity(integrity, bytes).is_ok())
        });
        let (content_type, bytes, reused) = if let Some((content_type, bytes)) = reused {
            (content_type, bytes, true)
        } else {
            let max = if library {
                limits.max_library_bytes
            } else {
                limits.max_resource_bytes
            };
            let Some(response) =
                session.fetch_within(&resource.url, resource.integrity.as_deref(), max)
            else {
                continue;
            };
            let content_type =
                content_type(response.content_type.as_deref(), &response.url, stylesheet);
            let bytes = if stylesheet {
                session.stylesheet(&response, MAX_IMPORT_DEPTH)
            } else {
                response.bytes
            };
            (content_type, bytes, false)
        };
        let path = asset_path(&resource.url);
        fetched_resources.push(FetchedResource {
            url: resource.url.to_string(),
            path: path.clone(),
            bytes: bytes.len() as u64,
            reused,
        });
        replacements.insert(resource.url.to_string(), path.clone());
        assets.push(AssetInput {
            path,
            content_type,
            bytes,
        });
    }
    Localized {
        html: rewrite_resources(html, base, &replacements),
        assets,
        fetched: fetched_resources,
        issues: session.issues,
    }
}

#[cfg(test)]
mod tests;
