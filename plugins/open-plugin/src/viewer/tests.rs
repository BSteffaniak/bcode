use std::path::Path;
use std::sync::Mutex;

use bmux_keyboard::Modifiers as KeyModifiers;

use super::*;

/// Answers from a fixed table; never reaches the network.
#[derive(Default)]
struct TableFetcher {
    responses: BTreeMap<String, (&'static str, Vec<u8>)>,
    requests: Mutex<Vec<String>>,
}

impl Fetcher for TableFetcher {
    fn fetch(
        &self,
        url: &url::Url,
        transport: &bcode_page::resources::Transport,
        _max_bytes: u64,
        _timeout: Duration,
    ) -> Result<bcode_page::resources::Fetched, String> {
        transport.admits(url)?;
        self.requests.lock().unwrap().push(url.to_string());
        let (content_type, body) = self
            .responses
            .get(url.as_str())
            .ok_or_else(|| "the server answered 404 Not Found".to_owned())?;
        Ok(bcode_page::resources::Fetched {
            bytes: body.clone(),
            content_type: Some((*content_type).to_owned()),
            url: url.clone(),
        })
    }
}

fn viewer_with(fetcher: Arc<dyn Fetcher + Send + Sync>) -> Viewer {
    let mut viewer = Viewer::new(
        bmux_html::HtmlEngine::simulator(),
        EngineSettings::default(),
        SourceRules::default(),
        fetcher,
        false,
        false,
    );
    viewer.resize(60, 20);
    viewer
}

fn viewer() -> Viewer {
    viewer_with(Arc::new(TableFetcher::default()))
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyStroke {
        key: code,
        modifiers: KeyModifiers::NONE,
    })
}

fn write(dir: &Path, name: &str, html: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, html).unwrap();
    path
}

fn file_name(viewer: &Viewer) -> String {
    match viewer.target() {
        Some(Target::File(path)) => path.file_name().unwrap().to_string_lossy().into_owned(),
        other => panic!("file target expected, got {other:?}"),
    }
}

#[test]
fn links_navigate_and_history_goes_back_and_forward() {
    let dir = tempfile::tempdir().unwrap();
    let first = write(
        dir.path(),
        "index.html",
        r#"<h1>Index</h1><p><a href="two.html">to two</a></p>"#,
    );
    write(dir.path(), "two.html", "<h1>Two</h1><p>second page</p>");
    let mut viewer = viewer();
    viewer.open(&Target::File(first));
    assert_eq!(file_name(&viewer), "index.html");
    assert!(!viewer.handle(&key(KeyCode::Tab)));
    assert!(!viewer.handle(&key(KeyCode::Enter)));
    assert_eq!(file_name(&viewer), "two.html", "{}", viewer.status());
    assert!(!viewer.handle(&key(KeyCode::Backspace)));
    assert_eq!(file_name(&viewer), "index.html");
    assert!(!viewer.handle(&Event::Key(KeyStroke {
        key: KeyCode::Right,
        modifiers: KeyModifiers {
            alt: true,
            ..KeyModifiers::NONE
        },
    })));
    assert_eq!(file_name(&viewer), "two.html");
    assert!(viewer.handle(&key(KeyCode::Char('q'))), "q exits");
}

#[test]
fn typing_goes_into_the_focused_field() {
    let dir = tempfile::tempdir().unwrap();
    let page = write(
        dir.path(),
        "form.html",
        r#"<form><label>Name <input id="name" name="name"></label></form><p id="echo">none</p>
        <script>document.getElementById('name').addEventListener('input', function (event) {
          document.getElementById('echo').textContent = 'typed ' + event.target.value;
        });</script>"#,
    );
    let mut viewer = viewer();
    viewer.open(&Target::File(page));
    viewer.handle(&key(KeyCode::Tab));
    for ch in "quiet".chars() {
        assert!(
            !viewer.handle(&key(KeyCode::Char(ch))),
            "q types into a field instead of quitting"
        );
    }
    assert_eq!(
        viewer
            .evaluate("document.getElementById('name').value")
            .unwrap(),
        "quiet"
    );
    assert_eq!(
        viewer
            .evaluate("document.getElementById('echo').textContent")
            .unwrap(),
        "typed quiet"
    );
    assert!(viewer.handle(&key(KeyCode::Escape)), "escape exits");
}

#[test]
fn scrolling_moves_through_long_pages() {
    let dir = tempfile::tempdir().unwrap();
    let body = (0..100).fold(String::new(), |mut body, i| {
        use std::fmt::Write as _;
        let _ = write!(body, "<p>line {i}</p>");
        body
    });
    let page = write(dir.path(), "long.html", &body);
    let mut viewer = viewer();
    viewer.open(&Target::File(page));
    viewer.handle(&key(KeyCode::Char('j')));
    assert_eq!(viewer.scroll_row(), 1);
    viewer.handle(&key(KeyCode::PageDown));
    assert!(viewer.scroll_row() > 10);
    viewer.handle(&key(KeyCode::Char('g')));
    assert_eq!(viewer.scroll_row(), 0);
}

#[test]
fn other_hosts_are_asked_about_before_the_page_shows() {
    let fetcher = Arc::new(TableFetcher {
        responses: BTreeMap::from([
            (
                "https://site.example/".to_owned(),
                (
                    "text/html",
                    br#"<p id=x>before</p><script src="https://cdn.example/lib.js"></script><script src="/own.js"></script>"#
                        .to_vec(),
                ),
            ),
            (
                "https://cdn.example/lib.js".to_owned(),
                ("text/javascript", b"window.fromCdn = 'cdn';".to_vec()),
            ),
            (
                "https://site.example/own.js".to_owned(),
                (
                    "text/javascript",
                    b"document.getElementById('x').textContent = 'own ' + (window.fromCdn || 'none');"
                        .to_vec(),
                ),
            ),
        ]),
        ..TableFetcher::default()
    });
    let mut viewer = viewer_with(fetcher.clone());
    viewer.open(&Target::Url(
        url::Url::parse("https://site.example/").unwrap(),
    ));
    assert!(viewer.prompting());
    assert_eq!(
        *fetcher.requests.lock().unwrap(),
        ["https://site.example/"],
        "nothing else is requested before the answer"
    );
    viewer.handle(&key(KeyCode::Char('y')));
    assert!(!viewer.prompting());
    assert_eq!(
        viewer
            .evaluate("document.getElementById('x').textContent")
            .unwrap(),
        "own cdn"
    );

    let mut declined = viewer_with(fetcher);
    declined.open(&Target::Url(
        url::Url::parse("https://site.example/").unwrap(),
    ));
    declined.handle(&key(KeyCode::Char('n')));
    assert_eq!(
        declined
            .evaluate("document.getElementById('x').textContent")
            .unwrap(),
        "own none"
    );
    assert!(
        declined.status().contains("cdn.example"),
        "{}",
        declined.status()
    );
}

#[test]
fn the_browser_opens_the_current_page() {
    static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    #[expect(
        clippy::unnecessary_wraps,
        reason = "a browser opener reports failures"
    )]
    fn record(target: &str) -> io::Result<()> {
        OPENED.lock().unwrap().push(target.to_owned());
        Ok(())
    }
    let dir = tempfile::tempdir().unwrap();
    let page = write(dir.path(), "a.html", "<p>a</p>");
    let mut viewer = viewer().with_browser(record);
    viewer.open(&Target::File(page));
    viewer.handle(&key(KeyCode::Char('o')));
    let opened = OPENED.lock().unwrap().clone();
    assert_eq!(opened.len(), 1);
    assert!(opened[0].ends_with("a.html"), "{opened:?}");
}

#[test]
fn a_page_from_stdin_reaches_the_browser_in_a_private_file_that_goes_with_the_viewer() {
    static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    #[expect(
        clippy::unnecessary_wraps,
        reason = "a browser opener reports failures"
    )]
    fn record(target: &str) -> io::Result<()> {
        OPENED.lock().unwrap().push(target.to_owned());
        Ok(())
    }
    let mut viewer = viewer().with_browser(record);
    let page = Fetched {
        target: Target::Stdin,
        html: "<p>piped</p>".to_owned(),
        origin: crate::load::Origin::Detached,
    };
    viewer.finish(page, Plan::default(), false, HistoryMove::Initial);
    viewer.handle(&key(KeyCode::Char('o')));
    let path = std::path::PathBuf::from(OPENED.lock().unwrap()[0].clone());
    assert!(std::fs::read_to_string(&path).unwrap().contains("piped"));
    assert!(!path.ends_with(format!("bcode-open-{}.html", std::process::id())));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    drop(viewer);
    assert!(!path.exists());
}

#[test]
fn mouse_presses_releases_and_drags_reach_the_page() {
    use bmux_tui::event::{MouseButton, MouseEvent};
    use bmux_tui::geometry::Point;
    let dir = tempfile::tempdir().unwrap();
    let page = write(
        dir.path(),
        "controls.html",
        r#"<p id="out">idle</p><button id="b">Go</button><input id="r" type="range" min="0" max="10" value="2">
        <script>document.getElementById('b').onclick = function () {
          document.getElementById('out').textContent = 'clicked';
        };</script>"#,
    );
    let mut viewer = viewer();
    viewer.open(&Target::File(page));
    let mouse = |viewer: &mut Viewer, kind, x, y| {
        assert!(!viewer.handle(&Event::Mouse(MouseEvent::new(kind, Point::new(x, y)))));
    };
    // The simulator paints the button on row 2 and the range's track on row 3.
    mouse(&mut viewer, MouseEventKind::Down(MouseButton::Left), 0, 2);
    mouse(&mut viewer, MouseEventKind::Up(MouseButton::Left), 0, 2);
    assert_eq!(
        viewer
            .evaluate("document.getElementById('out').textContent")
            .unwrap(),
        "clicked"
    );
    mouse(&mut viewer, MouseEventKind::Down(MouseButton::Left), 0, 3);
    mouse(&mut viewer, MouseEventKind::Drag(MouseButton::Left), 11, 3);
    mouse(&mut viewer, MouseEventKind::Up(MouseButton::Left), 11, 30);
    assert_eq!(
        viewer
            .evaluate("document.getElementById('r').value")
            .unwrap(),
        "10"
    );
}

/// With the native engine, the viewer lists only the rows around its view, finishes a
/// layout that stopped below them at the next tick, and lays out again as it scrolls away.
#[cfg(any(feature = "html-pages", feature = "html-pages-quickjs"))]
#[test]
fn the_native_engine_lists_the_rows_around_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let body = (0..600).fold(String::new(), |mut body, i| {
        use std::fmt::Write as _;
        let _ = write!(body, "<p>line {i}</p>");
        body
    });
    let page = write(dir.path(), "long.html", &body);
    let mut viewer = Viewer::new(
        bmux_html::HtmlEngine::native(),
        EngineSettings::default(),
        SourceRules::default(),
        Arc::new(TableFetcher::default()),
        false,
        false,
    );
    viewer.resize(60, 20);
    viewer.open(&Target::File(page));
    let listed = |viewer: &Viewer| viewer.snapshot().unwrap().root_rows.clone().unwrap();
    assert!(listed(&viewer).end < 400, "{:?}", listed(&viewer));
    // The rest of a progressive layout lands at the next tick.
    for _ in 0..4 {
        if !viewer.snapshot().unwrap().pending {
            break;
        }
        viewer.tick();
    }
    assert!(!viewer.snapshot().unwrap().pending);
    assert!(viewer.snapshot().unwrap().rows >= 600);
    viewer.handle(&key(KeyCode::Char('G')));
    let bottom = viewer.scroll_row();
    assert!(bottom > 500);
    let rows = listed(&viewer);
    assert!(
        rows.start <= bottom && bottom < rows.end,
        "{rows:?} lists the view at {bottom}"
    );
    let text: String = viewer
        .snapshot()
        .unwrap()
        .runs
        .iter()
        .map(|run| run.text.as_str())
        .collect();
    assert!(text.contains("line 599"));
}
