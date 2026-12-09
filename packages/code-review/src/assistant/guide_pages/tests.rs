//! Remote repositories and page section ids.

use super::*;

#[test]
fn github_remotes_name_their_repository() {
    for url in [
        "https://github.com/acme/widgets.git",
        "https://github.com/acme/widgets",
        "git@github.com:acme/widgets.git",
        "ssh://git@github.com/acme/widgets/",
    ] {
        assert_eq!(
            github_repository_of_url(url).as_deref(),
            Some("acme/widgets"),
            "{url}"
        );
    }
    assert_eq!(
        github_repository_of_url("https://gitlab.com/acme/widgets"),
        None
    );
}

#[test]
fn new_pages_take_the_next_section_id() {
    let row = |section: &str| GuidePage {
        guide_id: "g".to_owned(),
        version: 1,
        page_id: section.to_owned(),
        page_version: 1,
        review_key: String::new(),
        session_id: None,
        section_id: section.to_owned(),
        page: PageRef {
            page_id: bcode_page_models::PageId::new("p").expect("id"),
            version: None,
            title: None,
            policy: bcode_page_models::PagePolicy::default(),
            fallback_text: String::new(),
            html: None,
            html_digest: String::new(),
            libraries: Vec::new(),
            library_artifact: None,
        },
        heads: BTreeMap::new(),
        created_at_ms: 0,
        updated_at_ms: 0,
    };
    assert_eq!(next_section_id(&[]), "s1");
    assert_eq!(next_section_id(&[row("s1"), row("s3")]), "s4");
}
