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
