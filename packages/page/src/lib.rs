#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Agent-authored HTML pages: inline fences, sanitization, content security policy,
//! self-contained export and the versioned page store.
//!
//! This crate is renderer-neutral. Terminal rendering lives at the TUI boundary
//! (`bmux_html_view`), browser serving in the page plugin.

pub mod components;
pub mod diagrams;
pub mod fence;
#[cfg(feature = "fetch")]
pub mod fetch;
pub mod frame;
pub mod html;
pub mod message;
pub mod resources;
pub mod store;
pub mod style;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use base64::Engine as _;
pub use bcode_page_models as models;
use bcode_page_models::{NetworkPolicy, PageId, PageLibrary, PagePolicy, PageRef, ScriptPolicy};
use sha2::Digest as _;

/// Longest fallback text, in bytes.
pub const MAX_FALLBACK_BYTES: usize = 4096;
/// Largest self-contained HTML carried inline by a [`PageRef`].
///
/// Applies to tool artifacts and message segments, and to the page's own HTML with its
/// non-library assets inlined: library assets ([`is_library_asset`]) are referenced by
/// digest instead and bounded by [`DEFAULT_MAX_LIBRARY_BYTES`]. Larger pages carry only
/// their fallback text, so a browser view needs the stored page. A resource bound for session
/// content, not a content cap: the stored page keeps all of it.
pub const MAX_INLINE_RENDER_BYTES: usize = 1024 * 1024;
pub use bcode_page_models::DEFAULT_MAX_LIBRARY_BYTES;

/// Whether a stored asset is a library: a fetched (external) script or stylesheet.
///
/// Pages reference libraries by digest instead of carrying them inline, so a library used by
/// many pages is stored and loaded once.
#[must_use]
pub fn is_library_asset(path: &str, content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    path.starts_with(&format!("{}/", resources::EXTERNAL_ASSET_DIR))
        && matches!(
            essence.as_str(),
            "text/javascript"
                | "application/javascript"
                | "application/x-javascript"
                | "text/ecmascript"
                | "application/ecmascript"
                | "text/css"
        )
}

/// Lowercase hex SHA-256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

/// Truncate `text` to at most `max` bytes on a character boundary, marking truncation.
///
/// The `...` marker is kept whole: truncating with `max` below 3 returns just the marker.
#[must_use]
pub fn bounded(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max.saturating_sub(3);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Renderer-neutral fallback text of a page: its title and visible text, bounded.
#[must_use]
pub fn fallback_text(title: Option<&str>, html: &str) -> String {
    let text = html::document_text(html);
    let mut out = String::new();
    if let Some(title) = title.or(text.title.as_deref()) {
        out.push_str(title);
    }
    if !text.text.is_empty() {
        if !out.is_empty() && !text.text.starts_with(out.as_str()) {
            out.push('\n');
        } else {
            out.clear();
        }
        out.push_str(&text.text);
    }
    if out.is_empty() {
        out.push_str("(empty page)");
    }
    bounded(&out, MAX_FALLBACK_BYTES)
}

fn hosts(policy: &PagePolicy) -> String {
    match &policy.network {
        NetworkPolicy::Deny => String::new(),
        NetworkPolicy::Allow { hosts } if hosts.is_empty() => " https: http:".to_owned(),
        NetworkPolicy::Allow { hosts } => hosts
            .iter()
            .filter(|host| {
                !host.is_empty()
                    && host.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'*' | b':')
                    })
            })
            .fold(String::new(), |mut out, host| {
                let _ = write!(out, " https://{host} http://{host}");
                out
            }),
    }
}

/// Content Security Policy of a page under `policy`.
///
/// * Everything not listed is denied (`default-src 'none'`), including plugins, frames,
///   `<base>` and form submission.
/// * Images, media, fonts and styles load from the page origin and `data:` URLs, plus the
///   policy's allowed hosts (every `http` and `https` host when it allows the network but
///   lists none). Images may also be `blob:` URLs. A listed host with characters other than
///   ASCII letters, digits, `.`, `-`, `*` and `:` is ignored.
/// * Inline styles are admitted.
/// * With `policy.js` on, inline scripts and event handlers run, the host's own included, and
///   scripts load from the page origin, `data:` URLs (how a self-contained export carries the
///   page's assets) and the allowed hosts.
/// * With `policy.js` off, only the host's own scripts run (live update): the inline scripts
///   `host_script_hashes` (`sha256-...`) name. The hashes are left out with `policy.js` on,
///   because a browser that sees one ignores `'unsafe-inline'`.
/// * Connections are admitted only when a script may run: to the page origin, and with
///   `policy.js` on also to the allowed hosts.
#[must_use]
pub fn content_security_policy(policy: &PagePolicy, host_script_hashes: &[String]) -> String {
    let network = hosts(policy);
    let (script, connect) = match policy.js {
        ScriptPolicy::On => (
            format!("'self' 'unsafe-inline' data:{network}"),
            format!("'self'{network}"),
        ),
        ScriptPolicy::Off if host_script_hashes.is_empty() => {
            ("'none'".to_owned(), "'none'".to_owned())
        }
        ScriptPolicy::Off => (
            host_script_hashes
                .iter()
                .map(|hash| format!("'{hash}'"))
                .collect::<Vec<_>>()
                .join(" "),
            "'self'".to_owned(),
        ),
    };
    format!(
        "default-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; \
         frame-src 'none'; img-src 'self' data: blob:{network}; media-src 'self' data:{network}; \
         font-src 'self' data:{network}; style-src 'self' 'unsafe-inline' data:{network}; \
         script-src {script}; connect-src {connect}"
    )
}

/// `sha256-<base64>` CSP source of an inline script body.
#[must_use]
pub fn script_hash(body: &str) -> String {
    format!(
        "sha256-{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(body.as_bytes()))
    )
}

/// A page's sanitized HTML with its assets inlined as `data:` URLs and a CSP `<meta>`
/// matching `policy`: one self-contained `.html` document.
///
/// Assets are inlined by [`html::inline_assets`], and `bc-*` elements become plain HTML
/// ([`html::link_bridge`]), as in the browser view.
#[must_use]
pub fn export_html(
    html: &str,
    assets: &BTreeMap<String, (String, Vec<u8>)>,
    policy: &PagePolicy,
) -> String {
    let csp = content_security_policy(policy, &[]).replace('"', "");
    let head = format!(
        "<meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\">"
    );
    html::inline_assets(&html::link_bridge(html), &data_urls(assets), Some(&head))
}

/// A page's sanitized HTML with its assets inlined as `data:` URLs, without a policy `<meta>`.
///
/// It is the renderable form carried by a [`PageRef`] (renderers apply the policy), which also
/// passes it through [`html::link_bridge`].
#[must_use]
pub fn self_contained_html(html: &str, assets: &BTreeMap<String, (String, Vec<u8>)>) -> String {
    if assets.is_empty() {
        return html.to_owned();
    }
    html::inline_assets(html, &data_urls(assets), None)
}

fn data_urls(assets: &BTreeMap<String, (String, Vec<u8>)>) -> BTreeMap<String, String> {
    assets
        .iter()
        .map(|(path, (content_type, bytes))| {
            (
                path.clone(),
                format!(
                    "data:{content_type};base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                ),
            )
        })
        .collect()
}

/// The [`PageRef`] of an inline `page` fence (sanitized, no assets).
#[must_use]
pub fn fence_page_ref(fence: &fence::PageFence, policy: &PagePolicy) -> PageRef {
    let (html, _) = html::sanitize(&fence.html);
    page_ref(
        fence.page_id.clone(),
        None,
        fence.title.clone(),
        policy.clone(),
        &html,
        &BTreeMap::new(),
    )
}

/// A [`PageRef`] of sanitized `html` and its resolved assets, all inlined.
#[must_use]
pub fn page_ref(
    page_id: PageId,
    version: Option<bcode_page_models::PageVersion>,
    title: Option<String>,
    policy: PagePolicy,
    html: &str,
    assets: &BTreeMap<String, (String, Vec<u8>)>,
) -> PageRef {
    page_ref_with_libraries(page_id, version, title, policy, html, assets, Vec::new())
}

/// A [`PageRef`] of sanitized `html` with `assets` inlined and `libraries` referenced by path.
///
/// Renderers load libraries by digest. The inline bound applies to the HTML with its inlined
/// assets only. [`PageRef::library_artifact`] is left `None` for the caller to set.
#[must_use]
pub fn page_ref_with_libraries(
    page_id: PageId,
    version: Option<bcode_page_models::PageVersion>,
    title: Option<String>,
    policy: PagePolicy,
    html: &str,
    assets: &BTreeMap<String, (String, Vec<u8>)>,
    libraries: Vec<PageLibrary>,
) -> PageRef {
    let text = html::document_text(html);
    let title = title.or(text.title);
    let export = html::link_bridge(&self_contained_html(html, assets));
    let fits = export.len() <= MAX_INLINE_RENDER_BYTES;
    PageRef {
        page_id,
        version,
        fallback_text: fallback_text(title.as_deref(), html),
        title,
        policy,
        html: fits.then_some(export),
        html_digest: sha256_hex(html.as_bytes()),
        libraries: if fits { libraries } else { Vec::new() },
        library_artifact: None,
    }
}

/// `page` with its libraries inlined from `bytes` (by library path: media type and bytes):
/// the self-contained form a browser view or an export needs. Libraries missing from `bytes`
/// stay referenced by path.
#[must_use]
pub fn inline_libraries(page: &PageRef, bytes: &BTreeMap<String, (String, Vec<u8>)>) -> PageRef {
    let mut inlined = page.clone();
    if let Some(html) = &page.html
        && !bytes.is_empty()
    {
        inlined.html = Some(html::inline_assets(html, &data_urls(bytes), None));
        inlined
            .libraries
            .retain(|library| !bytes.contains_key(&library.path));
    }
    if inlined.libraries.is_empty() {
        inlined.library_artifact = None;
    }
    inlined
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_page_models::PageOpen;
    use std::collections::BTreeSet;

    #[test]
    fn csp_follows_script_and_network_policy() {
        let off = PagePolicy {
            js: ScriptPolicy::Off,
            ..PagePolicy::default()
        };
        let csp = content_security_policy(&off, &[]);
        assert!(csp.contains("script-src 'none'"));
        assert!(csp.contains("connect-src 'none'"));
        assert!(csp.contains("default-src 'none'"));
        assert!(!csp.contains("https:"));
        let hash = script_hash("x()");
        let live = content_security_policy(&off, std::slice::from_ref(&hash));
        assert!(live.contains(&format!("script-src '{hash}'")));
        assert!(live.contains("connect-src 'self'"));
        let on = PagePolicy {
            js: ScriptPolicy::On,
            network: NetworkPolicy::Allow {
                hosts: BTreeSet::from(["cdn.example".to_owned(), "bad host;".to_owned()]),
            },
            ..PagePolicy::default()
        };
        let csp = content_security_policy(&on, std::slice::from_ref(&hash));
        assert!(
            !csp.contains("sha256-"),
            "a hash makes browsers ignore 'unsafe-inline': {csp}"
        );
        assert!(csp.contains("script-src 'self' 'unsafe-inline' data: https://cdn.example"));
        assert!(!csp.contains("bad host"));
    }

    #[test]
    fn export_is_self_contained_with_policy_meta() {
        let assets = BTreeMap::from([(
            "dot.png".to_owned(),
            ("image/png".to_owned(), vec![1, 2, 3]),
        )]);
        let out = export_html(
            "<!DOCTYPE html><html><head><title>T</title></head><body><img src=dot.png></body></html>",
            &assets,
            &PagePolicy {
                js: ScriptPolicy::Off,
                open: PageOpen::File,
                ..PagePolicy::default()
            },
        );
        assert!(out.contains("src=\"data:image/png;base64,AQID\""), "{out}");
        assert!(out.contains("http-equiv=\"Content-Security-Policy\""));
        assert!(out.contains("script-src 'none'"));
        assert!(out.contains("<title>T</title></head><body>"), "{out}");
    }

    #[test]
    fn exports_expand_components() {
        let out = export_html(
            "<bc-callout kind=note title=N>text</bc-callout><bc-file path=\"a.rs\">a</bc-file>",
            &BTreeMap::new(),
            &PagePolicy::default(),
        );
        assert!(out.contains("class=\"bc-callout "), "{out}");
        assert!(out.contains("href=\"bcode://open?file=a.rs\""), "{out}");
        assert!(!out.contains("<bc-"), "{out}");
    }

    #[test]
    fn fence_refs_carry_fallback_and_content_identity() {
        let fence =
            &fence::page_fences("```page title=Greeting\n<p>Hello <b>you</b></p>\n```\n")[0];
        let page = fence_page_ref(fence, &PagePolicy::default());
        assert_eq!(page.title.as_deref(), Some("Greeting"));
        assert_eq!(page.fallback_text, "Greeting\nHello you");
        assert!(
            page.html
                .as_deref()
                .is_some_and(|html| html.contains("<b>you</b>"))
        );
        assert_eq!(page.html_digest, sha256_hex(b"<p>Hello <b>you</b></p>\n"));
    }

    #[test]
    fn bounded_text_respects_char_boundaries() {
        assert_eq!(bounded("héllo", 4), "h...");
        assert_eq!(bounded("hi", 4), "hi");
    }
}
