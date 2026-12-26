//! Pages in a real browser: Chrome or Chromium loads what the plugin serves and exports.
//!
//! The browser is `BCODE_TEST_BROWSER`, or the first one of the usual names on `PATH`. Without
//! one the tests only say that they were skipped.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use bcode_page_models::{NetworkPolicy, PagePolicy, ScriptPolicy};
use bcode_page_plugin::serve::{PageKey, PageServer, PageSource, ServedVersion};

const NAMES: [&str; 4] = [
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
];

fn browser() -> Option<PathBuf> {
    if let Some(browser) = std::env::var_os("BCODE_TEST_BROWSER") {
        return Some(browser.into());
    }
    let path = std::env::var_os("PATH")?;
    let found = std::env::split_paths(&path)
        .flat_map(|dir| NAMES.map(|name| dir.join(name)))
        .find(|candidate| candidate.is_file());
    if found.is_none() {
        eprintln!("skipped: no Chrome or Chromium on PATH");
    }
    found
}

fn command(browser: &Path, profile: &Path) -> Command {
    let mut command = Command::new(browser);
    command
        .args([
            "--headless=new",
            // The test loads only its own pages, and a CI container may not allow the sandbox.
            "--no-sandbox",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--no-first-run",
            "--disable-background-networking",
        ])
        .arg(format!("--user-data-dir={}", profile.display()));
    command
}

/// The document at `url` as it is once it loaded and its scripts ran.
fn loaded(browser: &Path, url: &str) -> String {
    let profile = tempfile::tempdir().unwrap();
    let output = command(browser, profile.path())
        .args(["--timeout=20000", "--dump-dom"])
        .arg(url)
        .output()
        .unwrap();
    let document = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        document.contains("<html"),
        "the browser loaded nothing: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    document
}

const PAGE: &str = "<!DOCTYPE html><html><head><title>Scripts</title>\
    <style>#styled{color:rgb(1, 2, 3)}</style></head><body>\
    <p id=inline>-</p><p id=clicked>-</p><p id=styled>-</p>\
    <button id=b onclick=\"document.getElementById('clicked').textContent='handler ran'\">b</button>\
    <script>\
    document.getElementById('inline').textContent='script ran';\
    document.getElementById('b').click();\
    var styled=document.getElementById('styled');\
    styled.textContent='color '+getComputedStyle(styled).color;\
    </script></body></html>";

fn policy(js: ScriptPolicy) -> PagePolicy {
    PagePolicy {
        js,
        ..PagePolicy::default()
    }
}

/// A loopback port, and the request paths browsers ask it for.
fn collector() -> (u16, Receiver<String>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, paths) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(count) if count > 0 => request.extend_from_slice(&buffer[..count]),
                    _ => break,
                }
            }
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            // Browsers also open connections they never use.
            let request = String::from_utf8_lossy(&request);
            if let Some(path) = request.split(' ').nth(1)
                && sender.send(path.to_owned()).is_err()
            {
                return;
            }
        }
    });
    (port, paths)
}

/// What the page at `url` reports to `reports` until it reports `/done`, and in the second
/// after that, in which a navigation it started may arrive somewhere.
fn reported(browser: &Path, url: &str, reports: &Receiver<String>) -> BTreeSet<String> {
    let profile = tempfile::tempdir().unwrap();
    let mut child = command(browser, profile.path())
        .arg("--remote-debugging-port=0")
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut deadline = Instant::now() + Duration::from_secs(30);
    let mut found = BTreeSet::new();
    while let Ok(path) = reports.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if path == "/done" {
            deadline = Instant::now() + Duration::from_secs(1);
        }
        found.insert(path);
    }
    let _ = child.kill();
    let _ = child.wait();
    found
}

/// `PAGE`'s scripts, then attempts to reach the host page, the reader's session and the network.
fn probing(reports: u16, elsewhere: u16) -> String {
    let script = format!(
        "function report(name,value){{new Image().src='http://127.0.0.1:{reports}/'\
         +encodeURIComponent(name+'='+value);}}\
         function refused(action){{try{{return action()?'no':'yes';}}catch(error){{return 'yes';}}}}\
         ['inline','clicked','styled'].forEach(function(id){{\
         report(id,document.getElementById(id).textContent);}});\
         localStorage.setItem('kept','1');report('storage',localStorage.getItem('kept'));\
         report('host page unreadable',refused(function(){{return parent.document;}}));\
         report('no window',refused(function(){{return window.open(location.href);}}));\
         report('bridge',bcode.send.toString()+Object.keys(bcode));\
         document.getElementById('handled').requestSubmit();\
         try{{top.location='http://127.0.0.1:{elsewhere}/top';}}catch(error){{}}\
         bcode.send('by itself').then(function(sent){{\
         document.getElementById('unhandled').requestSubmit();report('sent',sent);\
         new Image().src='http://127.0.0.1:{elsewhere}/image';\
         new Image().src='http://127.0.0.1:{reports}/done';\
         setTimeout(function(){{location='http://127.0.0.1:{elsewhere}/frame';}},300);}});"
    );
    let forms = format!(
        "<form id=handled onsubmit=\"event.preventDefault();\
         report('form',new FormData(this).get('color'));\"><input name=color value=blue></form>\
         <form id=unhandled action=\"http://127.0.0.1:{elsewhere}/form\"><input name=a value=b></form>"
    );
    PAGE.replace(
        "</body>",
        &format!("{forms}<script>{script}</script></body>"),
    )
}

fn served(html: String, js: ScriptPolicy, reports: u16) -> ServedVersion {
    ServedVersion {
        digest: bcode_page::sha256_hex(html.as_bytes()),
        html,
        assets: BTreeMap::new(),
        policy: PagePolicy {
            network: NetworkPolicy::Allow {
                hosts: BTreeSet::from([format!("127.0.0.1:{reports}")]),
            },
            ..policy(js)
        },
        title: None,
    }
}

fn key(page_id: &str) -> PageKey {
    PageKey {
        session: Some("s".to_owned()),
        source: PageSource::Client,
        page_id: page_id.to_owned(),
    }
}

#[test]
fn a_served_page_runs_its_scripts_and_stays_in_its_frame() {
    let Some(browser) = browser() else { return };
    let (reports, received) = collector();
    let (elsewhere, leaked) = collector();
    let server = PageServer::default();
    let html = probing(reports, elsewhere);
    let url = server
        .serve(&key("on"), None, served(html, ScriptPolicy::On, reports))
        .unwrap();
    let found = reported(&browser, &url, &received);
    for expected in [
        "/inline%3Dscript%20ran",
        "/clicked%3Dhandler%20ran",
        "/styled%3Dcolor%20rgb(1%2C%202%2C%203)",
        "/storage%3D1",
        "/host%20page%20unreadable%3Dyes",
        "/no%20window%3Dyes",
        "/form%3Dblue",
        // No reader acted, so the host page did not even take the proposal.
        "/sent%3Dfalse",
        "/done",
    ] {
        assert!(found.contains(expected), "{expected}: {found:?}");
    }
    let bridge = found
        .iter()
        .find(|path| path.starts_with("/bridge%3Dfunction"))
        .expect("the source of bcode.send");
    let token = url.split('/').nth(4).unwrap();
    assert!(!bridge.contains(token), "{bridge}");
    assert_eq!(
        leaked.try_iter().collect::<Vec<_>>(),
        Vec::<String>::new(),
        "neither the window, the frame nor a form went elsewhere"
    );
    assert!(server.take_messages("s").messages.is_empty());
    server.shutdown();
}

/// The host page's script around a page that asks for links, with a reader who acts from the
/// second one on. `#log` holds what the bar showed.
const LINKS: &str = r#"<!DOCTYPE html><html><body data-version="1"><iframe id="page"></iframe>
<div id="bar" hidden></div><ul id="log"></ul><script>
var acts = false;
Object.defineProperty(navigator, 'userActivation', { value: { get isActive() { return acts; } } });
window.EventSource = function () { this.addEventListener = function () {}; };
var ask = "parent.postMessage({bcodePage:'link',href:'https://early.example/'},'*');"
  + "setTimeout(function(){['a','b','c','d'].forEach(function(id){document.getElementById(id).click();});},300);";
document.getElementById('page').dataset.src = 'data:text/html,' + encodeURIComponent(
  '<a id=a href="https://first.example/">1</a><a id=b href=" mailto:a@example.com">2</a>'
  + '<a id=c href="tel:+123">3</a><a id=d href="bcode://open?file=a">4</a>'
  + '<script>SCRIPT;' + ask + '<\/script>');
function log() {
  var bar = document.getElementById('bar'), link = bar.querySelector('a'), item = document.createElement('li');
  item.textContent = bar.hidden ? 'closed' : link.textContent + ' ' + link.hasAttribute('href');
  document.getElementById('log').append(item);
}
setTimeout(function () { log(); acts = true; }, 200);
setTimeout(log, 600);
setTimeout(function next() {
  log();
  if (document.getElementById('bar').hidden) return;
  document.querySelector('#bar button').click();
  log();
  setTimeout(next, 700);
}, 1500);
</script><script>HOST</script></body></html>"#;

#[test]
fn the_host_page_offers_links_one_after_the_other() {
    let Some(browser) = browser() else { return };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("links.html");
    let script = bcode_page::frame::LINKS.replace('\'', "\\'");
    let html = LINKS
        .replace("SCRIPT", &script)
        .replace("HOST", include_str!("../src/host_page.js"));
    std::fs::write(&file, html).unwrap();
    let profile = tempfile::tempdir().unwrap();
    let output = command(&browser, profile.path())
        .args(["--virtual-time-budget=8000", "--dump-dom"])
        .arg(format!("file://{}", file.display()))
        .output()
        .unwrap();
    let document = String::from_utf8_lossy(&output.stdout);
    let shown = document
        .split("<li>")
        .skip(1)
        .filter_map(|item| item.split("</li>").next())
        .collect::<Vec<_>>();
    assert_eq!(
        shown,
        [
            "closed",
            "https://first.example/ false",
            "https://first.example/ true",
            "mailto:a@example.com false",
            "mailto:a@example.com true",
            "tel:+123 false",
            "tel:+123 true",
            "closed",
            "closed",
        ],
        "{document}"
    );
}

#[test]
fn a_served_page_runs_nothing_with_scripts_off() {
    let Some(browser) = browser() else { return };
    let (reports, received) = collector();
    let (elsewhere, leaked) = collector();
    let server = PageServer::default();
    let html = probing(reports, elsewhere).replace(
        "</body>",
        &format!("<img src=\"http://127.0.0.1:{reports}/done\"></body>"),
    );
    let url = server
        .serve(&key("off"), None, served(html, ScriptPolicy::Off, reports))
        .unwrap();
    let found = reported(&browser, &url, &received);
    assert_eq!(found, BTreeSet::from(["/done".to_owned()]));
    assert_eq!(leaked.try_iter().count(), 0);
    server.shutdown();
}

#[test]
fn an_export_admits_no_script_whatever_comes_before_its_head() {
    let Some(browser) = browser() else { return };
    let dir = tempfile::tempdir().unwrap();
    std::thread::scope(|scope| {
        for (index, before) in ["\u{a0}", "\u{b}", "&nbsp;", "</br>", "\u{0}"]
            .into_iter()
            .enumerate()
        {
            let file = dir.path().join(format!("{index}.html"));
            let page = PAGE.replace("<head>", &format!("{before}<head>"));
            let export =
                bcode_page::export_html(&page, &BTreeMap::new(), &policy(ScriptPolicy::Off));
            std::fs::write(&file, export).unwrap();
            let browser = &browser;
            scope.spawn(move || {
                let document = loaded(browser, &format!("file://{}", file.display()));
                assert!(
                    document.contains("<p id=\"inline\">-</p>"),
                    "{before:?}: {document}"
                );
            });
        }
    });
}

#[test]
fn an_export_keeps_its_head_and_runs_its_scripts_only_with_scripts_on() {
    let Some(browser) = browser() else { return };
    let dir = tempfile::tempdir().unwrap();
    let load = |js, name: &str| {
        let file = dir.path().join(name);
        let export = bcode_page::export_html(PAGE, &BTreeMap::new(), &policy(js));
        std::fs::write(&file, export).unwrap();
        loaded(&browser, &format!("file://{}", file.display()))
    };
    let (on, off) = std::thread::scope(|scope| {
        let on = scope.spawn(|| load(ScriptPolicy::On, "on.html"));
        let off = scope.spawn(|| load(ScriptPolicy::Off, "off.html"));
        (on.join().unwrap(), off.join().unwrap())
    });
    for expected in ["script ran", "handler ran", "color rgb(1, 2, 3)"] {
        assert!(on.contains(&format!(">{expected}</p>")), "{expected}: {on}");
    }
    assert!(on.contains("<title>Scripts</title>"), "{on}");
    for id in ["inline", "clicked", "styled"] {
        assert!(
            off.contains(&format!("<p id=\"{id}\">-</p>")),
            "{id}: {off}"
        );
    }
}
