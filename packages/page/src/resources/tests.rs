use std::cell::RefCell;

use super::*;

/// Answers from a fixed table and records what it was asked.
#[derive(Default)]
struct TableFetcher {
    responses: BTreeMap<String, (Option<&'static str>, Vec<u8>)>,
    requests: RefCell<Vec<String>>,
}

impl TableFetcher {
    fn with(mut self, url: &str, content_type: Option<&'static str>, body: &[u8]) -> Self {
        self.responses
            .insert(url.to_owned(), (content_type, body.to_vec()));
        self
    }
}

impl Fetcher for TableFetcher {
    fn fetch(
        &self,
        url: &Url,
        transport: &Transport,
        max_bytes: u64,
        _timeout: Duration,
    ) -> Result<Fetched, String> {
        transport.admits(url)?;
        self.requests.borrow_mut().push(url.to_string());
        let (content_type, body) = self
            .responses
            .get(url.as_str())
            .ok_or_else(|| "the server answered 404 Not Found".to_owned())?;
        if body.len() as u64 > max_bytes {
            return Err(format!("it is larger than {max_bytes} bytes"));
        }
        Ok(Fetched {
            bytes: body.clone(),
            content_type: content_type.map(ToOwned::to_owned),
            url: url.clone(),
        })
    }
}

fn urls(resources: &[ResourceRef]) -> Vec<String> {
    resources.iter().map(|r| r.url.to_string()).collect()
}

fn all(html: &str) -> BTreeSet<String> {
    discover(html, None)
        .into_iter()
        .map(|r| r.url.to_string())
        .collect()
}

fn localize_all(html: &str, fetcher: &TableFetcher, limits: FetchLimits) -> Localized {
    localize(
        html,
        None,
        &all(html),
        &SourceRules::default(),
        &Transport::default(),
        fetcher,
        limits,
    )
}

const CHART: &str = "https://cdn.jsdelivr.net/npm/chart.js@4.4.1/dist/chart.umd.min.js";

#[test]
fn discovers_embedded_network_resources_once_in_document_order() {
    let html = format!(
        r#"<html><head>
        <link rel="stylesheet" href="https://cdn.example/a.css" integrity="sha384-x">
        <link rel="canonical" href="https://example.com/">
        <link rel="icon" href="//cdn.example/favicon.png">
        <style>@import url("https://fonts.example/f.css"); body {{ background: url('https://img.example/bg.png') }}</style>
        <script src="{CHART}"></script>
        </head><body>
        <a href="https://example.com/next">next</a>
        <img src="https://img.example/a.png" srcset="https://img.example/a2.png 2x, local.png 3x">
        <div style="background-image:url(https://img.example/tile.png)"></div>
        <video poster="https://img.example/p.png"><source src="https://media.example/v.mp4"></video>
        <img src="https://img.example/a.png"><img src="data:image/png;base64,AA"><img src="local.png">
        <script>const s = "https://not.a.resource/x.js";</script>
        </body></html>"#
    );
    let found = discover(&html, None);
    assert_eq!(
        urls(&found),
        [
            "https://cdn.example/a.css",
            "https://cdn.example/favicon.png",
            "https://fonts.example/f.css",
            "https://img.example/bg.png",
            CHART,
            "https://img.example/a.png",
            "https://img.example/a2.png",
            "https://img.example/tile.png",
            "https://img.example/p.png",
            "https://media.example/v.mp4",
        ]
    );
    assert_eq!(found[0].kind, ResourceKind::Stylesheet);
    assert_eq!(found[0].integrity.as_deref(), Some("sha384-x"));
    assert_eq!(
        found[2].kind,
        ResourceKind::Stylesheet,
        "@import is a stylesheet"
    );
    assert_eq!(found[4].kind, ResourceKind::Script);
}

#[test]
fn relative_references_are_resources_only_with_a_base() {
    let html = r#"<img src="img/a.png"><script src="/app.js"></script><a href="other.html">x</a>"#;
    assert_eq!(discover(html, None), []);
    let base = Url::parse("https://site.example/docs/page.html").unwrap();
    assert_eq!(
        urls(&discover(html, Some(&base))),
        [
            "https://site.example/docs/img/a.png",
            "https://site.example/app.js"
        ]
    );
}

#[test]
fn css_references_skip_comments_and_keep_unrelated_text() {
    let css = r#"/* url(https://no.example/x.png) */ a { background: URL( "https://a.example/q.png" ) } @import 'https://b.example/c.css' screen; b{content:"url(not)"}"#;
    let refs = css_refs(css);
    let values: Vec<_> = refs.iter().map(|r| (r.value.as_str(), r.import)).collect();
    assert_eq!(
        values,
        [
            ("https://a.example/q.png", false),
            ("https://b.example/c.css", true)
        ]
    );
    let out = rewrite_css(css, None, &mut |url, _| {
        Some(format!("local/{}", url.host_str().unwrap()))
    })
    .unwrap();
    assert_eq!(
        out,
        r#"/* url(https://no.example/x.png) */ a { background: url("local/a.example") } @import url("local/b.example") screen; b{content:"url(not)"}"#
    );
}

#[test]
fn localizing_rewrites_fetched_resources_to_assets_and_drops_integrity() {
    let js = b"window.Chart = function(){};";
    let integrity = format!(
        "sha384-{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha384::digest(js))
    );
    let html = format!(
        r#"<script src="{CHART}" integrity="{integrity}" crossorigin="anonymous"></script><img src="https://img.example/a.png" alt="a"><a href="https://example.com/">link</a>"#
    );
    let fetcher = TableFetcher::default()
        .with(CHART, Some("application/javascript; charset=utf-8"), js)
        .with("https://img.example/a.png", Some("image/png"), b"PNG");
    let out = localize_all(&html, &fetcher, FetchLimits::default());
    assert!(out.issues.is_empty(), "{:?}", out.issues);
    let script_path = asset_path(&Url::parse(CHART).unwrap());
    assert!(script_path.starts_with("ext/") && script_path.ends_with("-chart.umd.min.js"));
    assert_eq!(
        out.html,
        format!(
            r#"<script src="{script_path}"></script><img src="{}" alt="a"><a href="https://example.com/">link</a>"#,
            asset_path(&Url::parse("https://img.example/a.png").unwrap())
        )
    );
    assert_eq!(out.assets.len(), 2);
    assert_eq!(out.assets[0].content_type, "application/javascript");
    assert_eq!(out.assets[0].bytes, js);
    assert_eq!(out.assets[1].content_type, "image/png");
    assert_eq!(out.fetched.len(), 2);
    // The stored page renders without the network: its assets inline as data: URLs.
    let assets = out
        .assets
        .iter()
        .map(|asset| {
            (
                asset.path.clone(),
                (asset.content_type.clone(), asset.bytes.clone()),
            )
        })
        .collect();
    let (sanitized, _) = crate::html::sanitize(&out.html);
    let contained = crate::self_contained_html(&sanitized, &assets);
    assert!(contained.contains("<script src=\"data:application/javascript;base64,"));
    assert!(!contained.contains("cdn.jsdelivr.net"));
}

#[test]
fn integrity_mismatches_are_reported_and_left_unfetched() {
    let html = format!(r#"<script src="{CHART}" integrity="sha256-AAAA sha512-BBBB"></script>"#);
    let fetcher = TableFetcher::default().with(CHART, None, b"tampered");
    let out = localize_all(&html, &fetcher, FetchLimits::default());
    assert_eq!(out.assets, []);
    assert_eq!(out.html, html, "the reference stays as it was");
    assert_eq!(out.issues.len(), 1);
    assert!(
        out.issues[0].reason.contains("integrity"),
        "{:?}",
        out.issues
    );
}

#[test]
fn integrity_uses_the_strongest_listed_algorithm() {
    let body = b"abc";
    let sha256 = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(body));
    let sha512 = base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(body));
    assert!(verify_integrity(&format!("sha256-{sha256}"), body).is_ok());
    assert!(verify_integrity(&format!("sha256-{sha256} sha512-{sha512}"), body).is_ok());
    // A weaker match does not satisfy a stronger listed algorithm.
    assert!(verify_integrity(&format!("sha256-{sha256} sha512-AAAA"), body).is_err());
    assert!(verify_integrity("md5-whatever", body).is_ok());
}

#[test]
fn limits_bound_count_size_and_total() {
    let html = r#"<img src="https://a.example/1.png"><img src="https://a.example/2.png"><img src="https://a.example/3.png">"#;
    let fetcher = TableFetcher::default()
        .with("https://a.example/1.png", None, &[1; 10])
        .with("https://a.example/2.png", None, &[2; 30])
        .with("https://a.example/3.png", None, &[3; 10]);
    let count = localize_all(
        html,
        &fetcher,
        FetchLimits {
            max_resources: 2,
            ..FetchLimits::default()
        },
    );
    assert_eq!(count.assets.len(), 2);
    assert!(count.issues[0].reason.contains("at most 2 resources"));
    let size = localize_all(
        html,
        &fetcher,
        FetchLimits {
            max_resource_bytes: 20,
            ..FetchLimits::default()
        },
    );
    assert_eq!(size.assets.len(), 2);
    assert_eq!(size.issues[0].url, "https://a.example/2.png");
    assert!(size.issues[0].reason.contains("larger than 20 bytes"));
    let total = localize_all(
        html,
        &fetcher,
        FetchLimits {
            max_page_bytes: 15,
            ..FetchLimits::default()
        },
    );
    assert_eq!(total.assets.len(), 1);
    assert_eq!(
        total
            .issues
            .iter()
            .map(|issue| issue.url.as_str())
            .collect::<Vec<_>>(),
        ["https://a.example/2.png", "https://a.example/3.png"]
    );
}

#[test]
fn only_approved_and_admitted_urls_are_fetched() {
    let html = r#"<script src="https://a.example/x.js"></script><script src="http://b.example/y.js"></script><script src="https://c.example/z.js"></script>"#;
    let fetcher = TableFetcher::default()
        .with("https://a.example/x.js", None, b"x")
        .with("http://b.example/y.js", None, b"y");
    let approved = BTreeSet::from([
        "https://a.example/x.js".to_owned(),
        "http://b.example/y.js".to_owned(),
    ]);
    let out = localize(
        html,
        None,
        &approved,
        &SourceRules::default(),
        &Transport::default(),
        &fetcher,
        FetchLimits::default(),
    );
    assert_eq!(
        *fetcher.requests.borrow(),
        ["https://a.example/x.js"],
        "plain HTTP and unapproved URLs are never requested"
    );
    assert_eq!(out.issues.len(), 1);
    assert_eq!(out.issues[0].reason, "only https resources are fetched");
    assert!(out.html.contains("https://c.example/z.js"));
}

#[test]
fn fetched_stylesheets_inline_same_origin_references_and_imports() {
    let html = r#"<link rel="stylesheet" href="https://cdn.example/lib/a.css">"#;
    let fetcher = TableFetcher::default()
        .with(
            "https://cdn.example/lib/a.css",
            Some("text/css"),
            b"@import 'b.css'; .x{background:url(img/x.png)} .y{background:url(https://other.example/y.png)}",
        )
        .with("https://cdn.example/lib/b.css", Some("text/css"), b"@font-face{src:url(f.woff2)}")
        .with("https://cdn.example/lib/f.woff2", None, b"FONT")
        .with("https://cdn.example/lib/img/x.png", Some("image/png"), b"PNG");
    let out = localize_all(html, &fetcher, FetchLimits::default());
    assert_eq!(
        out.assets.len(),
        1,
        "nested resources live inside the stylesheet"
    );
    let css = String::from_utf8(out.assets[0].bytes.clone()).unwrap();
    let font = format!(
        "data:font/woff2;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(b"FONT")
    );
    let imported = format!(
        "data:text/css;base64,{}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("@font-face{{src:url(\"{font}\")}}"))
    );
    assert!(
        css.contains(&format!("@import url(\"{imported}\")")),
        "{css}"
    );
    assert!(css.contains("url(\"data:image/png;base64,UE5H\")"), "{css}");
    assert!(css.contains("url(https://other.example/y.png)"), "{css}");
    assert_eq!(out.issues.len(), 1);
    assert_eq!(out.issues[0].url, "https://other.example/y.png");
}

#[test]
fn imports_stop_at_the_depth_bound() {
    let html = r#"<link rel="stylesheet" href="https://cdn.example/0.css">"#;
    let fetcher = TableFetcher::default()
        .with("https://cdn.example/0.css", None, b"@import '1.css';")
        .with("https://cdn.example/1.css", None, b"@import '2.css';")
        .with("https://cdn.example/2.css", None, b"@import '3.css';")
        .with("https://cdn.example/3.css", None, b"x{}");
    let out = localize_all(html, &fetcher, FetchLimits::default());
    assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
    assert_eq!(out.issues[0].url, "https://cdn.example/3.css");
}

#[test]
fn duplicate_references_fetch_and_store_once() {
    let html = r#"<img src="https://a.example/p.png"><img src="https://a.example/p.png#frag"><div style="background:url(https://a.example/p.png)"></div>"#;
    let fetcher = TableFetcher::default().with("https://a.example/p.png", None, b"P");
    let out = localize_all(html, &fetcher, FetchLimits::default());
    assert_eq!(fetcher.requests.borrow().len(), 1);
    assert_eq!(out.assets.len(), 1);
    assert!(!out.html.contains("a.example"), "{}", out.html);
}

#[test]
fn source_rules_match_hosts_subdomains_and_exact_urls() {
    let rules = SourceRules {
        allow: vec![
            "cdn.jsdelivr.net".to_owned(),
            "*.example.com".to_owned(),
            "https://unpkg.com/d3@7.9.0/dist/d3.min.js".to_owned(),
        ],
        ask: vec!["static.example.com".to_owned()],
        deny: vec![
            "unpkg.com".to_owned(),
            "https://cdn.jsdelivr.net/npm/evil@1/x.js".to_owned(),
        ],
    };
    let decide = |url: &str| rules.decide(&Url::parse(url).unwrap());
    assert_eq!(decide(CHART), SourceDecision::Allow);
    assert_eq!(decide("https://CDN.jsdelivr.net/x"), SourceDecision::Allow);
    assert_eq!(
        decide("https://cdn.jsdelivr.net/npm/evil@1/x.js"),
        SourceDecision::Deny
    );
    assert_eq!(decide("https://a.example.com/x"), SourceDecision::Allow);
    assert_eq!(decide("https://example.com/x"), SourceDecision::Ask);
    assert_eq!(decide("https://static.example.com/x"), SourceDecision::Ask);
    assert_eq!(decide("https://unpkg.com/react"), SourceDecision::Deny);
    assert_eq!(
        decide("https://unpkg.com/d3@7.9.0/dist/d3.min.js"),
        SourceDecision::Allow,
        "an exact URL outranks its host"
    );
    assert_eq!(decide("https://other.example/x"), SourceDecision::Ask);
    let deny_wins = SourceRules {
        allow: vec!["a.example".to_owned()],
        ask: Vec::new(),
        deny: vec!["a.example".to_owned()],
    };
    assert_eq!(
        deny_wins.decide(&Url::parse("https://a.example/").unwrap()),
        SourceDecision::Deny
    );
}

#[test]
fn transport_admits_https_the_opened_origin_and_test_loopback() {
    let https = Url::parse("https://a.example/x").unwrap();
    let http = Url::parse("http://a.example/x").unwrap();
    let local = Url::parse("http://127.0.0.1:8080/x").unwrap();
    let strict = Transport::default();
    assert!(strict.admits(&https).is_ok());
    assert!(strict.admits(&http).is_err());
    assert!(strict.admits(&local).is_err());
    let opened = Transport {
        http_origin: Some(http.origin()),
        ..Transport::default()
    };
    assert!(opened.admits(&http).is_ok());
    assert!(opened.admits(&local).is_err());
    let tests = Transport {
        loopback_http: true,
        ..Transport::default()
    };
    assert!(tests.admits(&local).is_ok());
    assert!(tests.admits(&http).is_err());
}

#[test]
fn asset_paths_are_safe_store_paths() {
    for url in [
        "https://a.example/",
        "https://a.example/..",
        "https://a.example/a%20b?.js",
        "https://a.example/.hidden",
    ] {
        let path = asset_path(&Url::parse(url).unwrap());
        assert!(path.starts_with("ext/"), "{path}");
        assert!(
            !path.contains(['?', '#', ':', '\\', ' ']) && !path.contains("/."),
            "{path}"
        );
    }
}

#[test]
fn libraries_have_their_own_size_cap() {
    let html =
        r#"<script src="https://a.example/big.js"></script><img src="https://a.example/big.png">"#;
    let fetcher = TableFetcher::default()
        .with("https://a.example/big.js", None, &[b' '; 40])
        .with("https://a.example/big.png", None, &[1; 40]);
    let limits = FetchLimits {
        max_resource_bytes: 20,
        max_library_bytes: 50,
        ..FetchLimits::default()
    };
    let out = localize_all(html, &fetcher, limits);
    assert_eq!(out.assets.len(), 1, "{:?}", out.issues);
    assert_eq!(out.assets[0].content_type, "text/javascript");
    assert_eq!(out.issues[0].url, "https://a.example/big.png");
    let capped = localize_all(
        html,
        &fetcher,
        FetchLimits {
            max_library_bytes: 30,
            ..limits
        },
    );
    assert_eq!(capped.assets.len(), 0);
    assert_eq!(capped.issues[0].url, "https://a.example/big.js");
    assert!(capped.issues[0].reason.contains("larger than 30 bytes"));
}

struct Known(BTreeMap<String, (String, Vec<u8>)>);

impl KnownResources for Known {
    fn known(&self, url: &Url) -> Option<(String, Vec<u8>)> {
        self.0.get(url.as_str()).cloned()
    }
}

#[test]
fn known_resources_are_reused_without_fetching() {
    let html = format!(r#"<script src="{CHART}"></script>"#);
    let fetcher = TableFetcher::default();
    let known = Known(BTreeMap::from([(
        CHART.to_owned(),
        ("text/javascript".to_owned(), b"window.Chart=1".to_vec()),
    )]));
    let out = localize_with(
        &html,
        None,
        &all(&html),
        &SourceRules::default(),
        &Transport::default(),
        &fetcher,
        FetchLimits::default(),
        &known,
    );
    assert_eq!(fetcher.requests.borrow().len(), 0, "nothing is fetched");
    assert_eq!(out.assets[0].bytes, b"window.Chart=1");
    assert!(out.fetched[0].reused);
    assert!(out.html.contains(&out.assets[0].path));
    // A known copy that does not match the element's integrity is fetched again.
    let pinned = format!(r#"<script src="{CHART}" integrity="sha256-AAAA"></script>"#);
    let out = localize_with(
        &pinned,
        None,
        &all(&pinned),
        &SourceRules::default(),
        &Transport::default(),
        &fetcher,
        FetchLimits::default(),
        &known,
    );
    assert_eq!(fetcher.requests.borrow().len(), 1);
    assert_eq!(out.assets.len(), 0);
}
