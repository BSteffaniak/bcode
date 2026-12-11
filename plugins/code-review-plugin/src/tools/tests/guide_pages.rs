//! Pages attached to a review: a page a bound session wrote becomes the review's pages guide,
//! its links resolved, read back through the plugin's guide tools.

use super::guide::line_text;
use super::{Harness, SESSION};
use bcode_code_review::ReviewData;
use bcode_code_review::assistant::guide_pages::{AttachOutcome, AttachPage};
use bcode_code_review::assistant::{ReviewRef, ReviewTools};
use bcode_code_review::testing::fixture::GitFixture;
use bcode_code_review_models::{GetGuideVersionRequest, GuideStatus};
use bcode_page_models::{PageId, PagePolicy, PageRef, PageVersion};
use serde_json::json;

fn page(id: &str, version: u32, html: String) -> PageRef {
    PageRef {
        page_id: PageId::new(id).expect("id"),
        version: Some(PageVersion(version)),
        title: Some(format!("Guide {id}")),
        policy: PagePolicy::default(),
        fallback_text: String::new(),
        html: Some(html),
        html_digest: format!("{id}-{version}"),
        libraries: Vec::new(),
        library_artifact: None,
    }
}

fn attach(harness: &Harness, page: PageRef) -> AttachOutcome {
    let data = ReviewData::default();
    let store = harness.store();
    let mut tools = ReviewTools::new(&data, &store);
    let review = tools
        .open(
            harness.fixture.root(),
            &ReviewRef::Session(SESSION.to_owned()),
        )
        .expect("open");
    tools
        .attach_page(
            &review,
            &AttachPage {
                session_id: SESSION.to_owned(),
                conversation: None,
                turn: None,
                page,
                model: Some("model-a".to_owned()),
                effort: Some("high".to_owned()),
            },
        )
        .expect("attach")
}

fn complete(harness: &Harness) -> Option<u32> {
    let data = ReviewData::default();
    let store = harness.store();
    let mut tools = ReviewTools::new(&data, &store);
    let review = tools
        .open(
            harness.fixture.root(),
            &ReviewRef::Session(SESSION.to_owned()),
        )
        .expect("open");
    tools.complete_pages(&review, SESSION).expect("complete")
}

#[test]
fn pages_a_session_writes_become_versions_of_the_reviews_pages_guide() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let path = GitFixture::modified_path(0);
    let line = harness.added_line(&path);
    let quote = line_text(&harness, &path, line);
    let overview = format!(
        "<h1>Overview</h1><p>Starts at <a href=\"{path}#L{line}\"><code>{quote}</code></a>, \
         see <a href=\"page:detail#more\">detail</a> and <a href=\"{path}@deadbeef1#L1\">bad</a>.</p>"
    );
    let AttachOutcome::Attached {
        guide_id,
        version,
        section_id,
        started,
    } = attach(&harness, page("overview", 1, overview.clone()))
    else {
        panic!("not attached");
    };
    assert_eq!((version, section_id.as_str(), started), (1, "s1", true));
    // The same page version again attaches nothing.
    assert!(matches!(
        attach(&harness, page("overview", 1, overview)),
        AttachOutcome::AlreadyAttached { .. }
    ));
    let detail = "<h1>Detail</h1><h2 id=\"more\">More</h2><p>Back to <a href=\"page:overview\">the overview</a>.</p>";
    let AttachOutcome::Attached {
        version, started, ..
    } = attach(&harness, page("detail", 1, detail.to_owned()))
    else {
        panic!("not attached");
    };
    assert_eq!((version, started), (1, false));

    let got = harness.json(
        "code_review.guide.get",
        &json!({"guide_id": guide_id, "include": ["bodies", "citations"]}),
        SESSION,
    );
    let text = got.to_string();
    assert!(text.contains("Guide overview"), "{text}");
    assert!(text.contains("Guide detail"), "{text}");
    assert!(text.contains("bcode://guide-page?section=s2"), "{text}");
    assert!(text.contains("bc-broken"), "{text}");

    let store = harness.store();
    let stored = store
        .guide_version(&GetGuideVersionRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            guide_id: guide_id.clone(),
            version: None,
        })
        .expect("version")
        .version
        .expect("exists")
        .version;
    assert_eq!(stored.status, GuideStatus::Generating);
    assert_eq!(stored.origin.model.as_deref(), Some("model-a"));
    assert_eq!(stored.outline.len(), 2);
    let verified = stored
        .citations
        .values()
        .filter(|citation| citation.verification.is_verified())
        .count();
    assert_eq!(verified, 1, "{:?}", stored.citations);
    assert_eq!(stored.outline[1].parts[1].id, "more");

    // The turn ended: the version completes, and a later revision starts the next version
    // carrying the other page.
    assert_eq!(complete(&harness), Some(1));
    assert_eq!(complete(&harness), None);
    let AttachOutcome::Attached {
        version,
        section_id,
        started,
        ..
    } = attach(
        &harness,
        page("detail", 2, detail.replace("Detail", "Details")),
    )
    else {
        panic!("not attached");
    };
    assert_eq!((version, section_id.as_str(), started), (2, "s2", true));
    let second = store
        .guide_version(&GetGuideVersionRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            guide_id,
            version: Some(2),
        })
        .expect("version")
        .version
        .expect("exists")
        .version;
    assert_eq!(second.based_on, Some(1));
    let titles: Vec<&str> = second
        .outline
        .iter()
        .map(|section| section.title.as_str())
        .collect();
    assert_eq!(titles, ["Guide overview", "Guide detail"]);
    assert!(second.outline[1].body.contains("Details"));
}

/// Attach `page` written by `writer` in `turn` of the conversation, on its own store handle (as
/// another thread or app would).
fn attach_in_turn(
    root: &std::path::Path,
    store: &bcode_code_review::ReviewStore,
    writer: &str,
    turn: &str,
    page: PageRef,
) -> AttachOutcome {
    let data = ReviewData::default();
    let mut tools = ReviewTools::new(&data, store);
    let review = tools
        .open(root, &ReviewRef::Session(SESSION.to_owned()))
        .expect("open");
    tools
        .attach_page(
            &review,
            &AttachPage {
                session_id: writer.to_owned(),
                conversation: Some(SESSION.to_owned()),
                turn: Some(turn.to_owned()),
                page,
                model: None,
                effort: None,
            },
        )
        .expect("attach")
}

#[test]
fn another_sessions_page_with_the_same_id_replaces_its_section() {
    let harness = Harness::new();
    harness.bind(SESSION);
    let root = harness.fixture.root().to_path_buf();
    let store = harness.store();
    let AttachOutcome::Attached {
        guide_id,
        section_id,
        ..
    } = attach_in_turn(
        &root,
        &store,
        "sub-agent-a",
        "turn-1",
        page("pr-1", 1, "<h1>First draft</h1>".to_owned()),
    )
    else {
        panic!("not attached");
    };
    assert_eq!(section_id, "s1");
    // Another sub-agent (or the conversation) cannot update sub-agent-a's page, so it writes its
    // own page with the same id: the guide shows it in that page's place.
    let AttachOutcome::Attached { section_id, .. } = attach_in_turn(
        &root,
        &store,
        "sub-agent-b",
        "turn-1",
        page("pr-1", 1, "<h1>Revised</h1>".to_owned()),
    ) else {
        panic!("not attached");
    };
    assert_eq!(section_id, "s1");
    let titles = section_titles(&store, &root, &guide_id);
    assert_eq!(titles, ["Guide pr-1"]);
    let version = store
        .guide_version(&GetGuideVersionRequest {
            repo_path: root,
            guide_id,
            version: None,
        })
        .expect("version")
        .version
        .expect("exists")
        .version;
    assert!(version.outline[0].body.contains("Revised"));
    assert!(!version.outline[0].body.contains("First draft"));
}

fn guides_of(harness: &mut Harness) -> Vec<String> {
    let got = harness.json("code_review.guide.get", &json!({}), SESSION);
    if let Some(id) = got["guide"]["guide_id"].as_str() {
        return vec![id.to_owned()];
    }
    got["guides"]
        .as_array()
        .map(|guides| {
            guides
                .iter()
                .filter_map(|guide| guide["guide_id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The section titles of the current version of `guide_id` (version 1 expected), sorted.
fn section_titles(
    store: &bcode_code_review::ReviewStore,
    root: &std::path::Path,
    guide_id: &str,
) -> Vec<String> {
    let version = store
        .guide_version(&GetGuideVersionRequest {
            repo_path: root.to_path_buf(),
            guide_id: guide_id.to_owned(),
            version: None,
        })
        .expect("version")
        .version
        .expect("exists")
        .version;
    assert_eq!(version.version, 1);
    let mut titles: Vec<String> = version
        .outline
        .iter()
        .map(|section| section.title.clone())
        .collect();
    titles.sort();
    titles
}

#[test]
fn pages_written_at_once_in_one_turn_land_in_one_guide_version() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let root = harness.fixture.root().to_path_buf();
    let store = harness.store();
    // Every write starts before any is joined, as parallel tool calls finish together.
    let mut threads = Vec::new();
    for n in 1..=5 {
        let (root, store) = (root.clone(), store.clone());
        threads.push(std::thread::spawn(move || {
            attach_in_turn(
                &root,
                &store,
                SESSION,
                "event:7",
                page(&format!("p{n}"), 1, format!("<h1>Page {n}</h1>")),
            )
        }));
    }
    let outcomes: Vec<AttachOutcome> = threads
        .into_iter()
        .map(|thread| thread.join().expect("thread"))
        .collect();
    let started = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, AttachOutcome::Attached { started: true, .. }))
        .count();
    assert_eq!(started, 1, "{outcomes:?}");
    let guides = guides_of(&mut harness);
    assert_eq!(guides.len(), 1, "{guides:?}");
    let titles = section_titles(&store, &root, &guides[0]);
    assert_eq!(
        titles,
        ["Guide p1", "Guide p2", "Guide p3", "Guide p4", "Guide p5"]
    );

    // The turn ended and the app restarted (the version completed): a page of the same turn
    // observed later still joins it, a sub-agent's page of that turn too, and a page of the next
    // turn starts the next version carrying them.
    assert_eq!(complete(&harness), Some(1));
    let late = attach_in_turn(
        &root,
        &store,
        SESSION,
        "event:7",
        page("p6", 1, "<h1>Six</h1>".to_owned()),
    );
    assert!(
        matches!(
            late,
            AttachOutcome::Attached {
                version: 1,
                started: false,
                ..
            }
        ),
        "{late:?}"
    );
    let child = attach_in_turn(
        &root,
        &store,
        "child-session",
        "event:7",
        page("c1", 1, "<h1>Child</h1>".to_owned()),
    );
    assert!(
        matches!(
            child,
            AttachOutcome::Attached {
                version: 1,
                started: false,
                ..
            }
        ),
        "{child:?}"
    );
    let next = attach_in_turn(
        &root,
        &store,
        SESSION,
        "event:20",
        page("p1", 2, "<h1>Page one again</h1>".to_owned()),
    );
    assert!(
        matches!(
            next,
            AttachOutcome::Attached {
                version: 2,
                started: true,
                ..
            }
        ),
        "{next:?}"
    );
    assert_eq!(guides_of(&mut harness).len(), 1);
}

#[test]
fn guide_status_lists_pages_link_results_and_the_hunks_no_page_links() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let path = GitFixture::modified_path(0);
    let line = harness.added_line(&path);
    let quote = line_text(&harness, &path, line);
    let overview = format!(
        "<html><head><meta name=\"guide-order\" content=\"0\"></head><body><h1>Overview</h1>\
         <h2 id=\"start\">Start</h2><p><a href=\"{path}#L{line}\"><code>{quote}</code></a> and \
         <a href=\"page:missing\">gone</a> then <a href=\"page:detail\">detail</a>.</p></body></html>"
    );
    attach(
        &harness,
        page("detail", 1, "<h1>Detail</h1><p>More.</p>".to_owned()),
    );
    attach(&harness, page("overview", 1, overview));
    let status = harness.json("code_review.guide_status", &json!({}), SESSION);
    // Titled after the page that comes first, though it was attached last.
    assert_eq!(status["title"], "Guide overview", "{status}");
    let pages = status["pages"].as_array().expect("pages");
    let ids: Vec<&str> = pages
        .iter()
        .filter_map(|page| page["page_id"].as_str())
        .collect();
    assert_eq!(ids, ["overview", "detail"], "{status}");
    let overview = &pages[0];
    assert_eq!(overview["order"], 0);
    assert_eq!(overview["headings"][1]["id"], "start");
    assert!(overview["bytes"].as_u64().unwrap_or(0) > 100, "{overview}");
    assert_eq!(overview["links"]["links"], 3, "{overview}");
    assert_eq!(overview["links"]["excerpt_verified"], 1, "{overview}");
    assert_eq!(overview["links"]["broken"], 1, "{overview}");
    assert_eq!(
        overview["broken_links"][0]["code"], "unknown_page",
        "{overview}"
    );
    assert_eq!(status["links"]["links"], 3);
    let coverage = &status["coverage"];
    let hunks = coverage["hunks"].as_u64().unwrap_or(0);
    let covered = coverage["covered"].as_u64().unwrap_or(0);
    assert!(covered >= 1 && hunks > covered, "{coverage}");
    let files = coverage["files"].as_array().expect("files");
    assert!(
        files.iter().all(|file| file["path"] != path.as_str()
            || file["uncovered_count"].as_u64() < file["hunks"].as_u64()),
        "{coverage}"
    );
    assert!(
        files.iter().any(|file| file["layer"].is_string()),
        "{coverage}"
    );
}

#[test]
fn guide_preferences_are_saved_listed_and_removed_unless_learning_is_off() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let saved = harness.json(
        "code_review.guide_preferences",
        &json!({"action": "add", "text": "For stacks, write a page per pull request"}),
        SESSION,
    );
    assert!(
        saved["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Tell the user"),
        "{saved}"
    );
    assert_eq!(
        saved["saved"]["user"][0],
        "For stacks, write a page per pull request"
    );
    harness.json(
        "code_review.guide_preferences",
        &json!({"action": "add", "scope": "repository", "text": "Start with a worked example"}),
        SESSION,
    );
    let got = harness.json("code_review.guide_preferences", &json!({}), SESSION);
    assert_eq!(
        got["saved"]["repository"][0], "Start with a worked example",
        "{got}"
    );
    assert_eq!(got["learn_preferences"], true);
    let removed = harness.json(
        "code_review.guide_preferences",
        &json!({"action": "remove", "text": "1"}),
        SESSION,
    );
    assert_eq!(removed["saved"]["user"], json!([]), "{removed}");

    harness.guide = Some(json!({"learn_preferences": false, "instructions": "Keep pages short."}));
    let refused = harness.call(
        "code_review.guide_preferences",
        &json!({"action": "add", "text": "Use diagrams"}),
        SESSION,
    );
    assert!(refused.is_error, "{}", refused.output);
    let got = harness.json("code_review.guide_preferences", &json!({}), SESSION);
    assert_eq!(got["instructions"], "Keep pages short.", "{got}");
}
