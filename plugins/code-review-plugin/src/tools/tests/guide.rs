//! Guided-review tools and the code reads at pinned revisions, driven through the plugin entry
//! point.

use super::{Harness, SESSION};
use bcode_code_review::testing::fixture::GitFixture;
use bcode_code_review_models::{
    BindReviewAssistantRequest, GetGuideVersionRequest, GetReviewAssistantRequest, GrantMode,
    GuideGrant, ReviewAssistantLookup,
};
use bcode_tool::{OP_LIST_TOOLS, ToolList};
use serde_json::{Value, json};

const GUIDE_TOOLS: [&str; 6] = [
    "code_review.guide.start",
    "code_review.guide.write",
    "code_review.guide.get",
    "code_review.guide.check",
    "code_review.guide.plan",
    "code_review.guide.export",
];
const CODE_TOOLS: [&str; 3] = [
    "code_review.search_code",
    "code_review.diff_hunks",
    "code_review.related_files",
];

/// A quote of `path` at `line` of the review's head (the last commit).
pub(super) fn line_text(harness: &Harness, path: &str, line: u32) -> String {
    harness
        .fixture
        .git(&["show", &format!("HEAD:{path}")])
        .lines()
        .nth(usize::try_from(line - 1).expect("line"))
        .expect("the line exists")
        .to_owned()
}

/// Give `session`'s binding `grant`.
fn grant(harness: &Harness, session: &str, grant: Option<GuideGrant>) {
    let store = harness.store();
    let mut binding = store
        .assistant_binding(&GetReviewAssistantRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            lookup: ReviewAssistantLookup::Session {
                session_id: session.to_owned(),
            },
        })
        .expect("binding")
        .binding
        .expect("bound");
    binding.guide_grant = grant;
    store
        .bind_assistant(BindReviewAssistantRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            binding,
        })
        .expect("bind");
}

/// Start a guide with an outline and write its step with a verified citation; returns the
/// guide id, the cited path, and the cited line.
fn started(harness: &mut Harness) -> (String, String, u32) {
    let path = GitFixture::modified_path(0);
    let line = harness.added_line(&path);
    let quote = line_text(harness, &path, line);
    let started = harness.json(
        "code_review.guide.start",
        &json!({
            "title": "Walkthrough",
            "directions": "focus on the first file",
            "outline": [
                {"id": "s1", "kind": "purpose", "title": "Purpose"},
                {"id": "s2", "kind": "scope", "title": "Scope"},
                {"id": "s3", "kind": "reading_order", "title": "Reading order", "children": [
                    {"id": "s3.1", "kind": "step", "title": "First file"}
                ]}
            ]
        }),
        SESSION,
    );
    assert_eq!(started["version"], 1, "{started}");
    assert_eq!(started["status"], "generating");
    assert_eq!(started["outline"].as_array().map(Vec::len), Some(4));
    assert_eq!(started["outline"][3]["state"]["kind"], "planned");
    let guide = started["guide_id"].as_str().expect("guide id").to_owned();
    let written = harness.json(
        "code_review.guide.write",
        &json!({
            "guide_id": guide,
            "ops": [
                {"op": "put_section", "id": "s1", "body": "Changes the first files."},
                {"op": "put_section", "id": "s3.1", "body": "The change starts here [[1]].",
                 "citations": [{"path": path, "start_line": line, "end_line": line, "quote": quote, "relation_hint": "diff"}]}
            ]
        }),
        SESSION,
    );
    assert_eq!(written["written"], true, "{written}");
    assert_eq!(written["citations"][0]["status"], "verified", "{written}");
    assert_eq!(written["citations"][0]["relation"], "changed", "{written}");
    (guide, path, line)
}

#[test]
fn guide_and_code_tools_are_listed_with_their_permissions() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let list: ToolList = harness
        .service(OP_LIST_TOOLS, &json!({}))
        .payload_json()
        .expect("list");
    for name in GUIDE_TOOLS.iter().chain(&CODE_TOOLS) {
        let tool = list
            .tools
            .iter()
            .find(|tool| tool.name == *name)
            .unwrap_or_else(|| panic!("{name} is listed"));
        assert_eq!(tool.input_schema["type"], "object", "{name}");
        let prepared = harness.prepare(name, &json!({"path": "src/lib.rs", "query": "x"}), SESSION);
        let metadata = &prepared.authorization[0].metadata;
        let writes = matches!(*name, "code_review.guide.start" | "code_review.guide.write");
        assert_eq!(
            metadata["permission_category"],
            if writes {
                "code_review.guide"
            } else {
                "code_review.read"
            },
            "{name}"
        );
        assert_eq!(
            metadata["requires_permission"], false,
            "{name} is allowed by default"
        );
        assert_eq!(
            list.discovery.get(*name).expect("discovery").read_only,
            !writes,
            "{name}"
        );
    }
}

#[test]
fn reads_declare_the_paths_they_read_so_deny_rules_apply() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let root = harness.fixture.root().to_path_buf();
    let declared = |harness: &mut Harness, tool: &str, arguments: Value| {
        harness.prepare(tool, &arguments, SESSION).authorization[0].metadata["operation"]
            .to_string()
    };
    let secret = root.join("src/.env").display().to_string();
    for (tool, arguments) in [
        (
            "code_review.search_code",
            json!({"query": "x", "paths": ["src/.env"]}),
        ),
        ("code_review.diff_hunks", json!({"path": "src/.env"})),
        ("code_review.related_files", json!({"path": "src/.env"})),
        (
            "code_review.guide.check",
            json!({"citations": [{"path": "src/.env", "start_line": 1, "end_line": 1}]}),
        ),
        (
            "code_review.guide.write",
            json!({"guide_id": "g", "ops": [{"op": "put_section", "id": "s1",
            "citations": [{"path": "src/.env", "start_line": 1, "end_line": 1}]}]}),
        ),
    ] {
        let operation = declared(&mut harness, tool, arguments);
        assert!(operation.contains(&secret), "{tool}: {operation}");
    }
    let whole = declared(
        &mut harness,
        "code_review.search_code",
        json!({"query": "x"}),
    );
    assert!(
        whole.contains(&root.display().to_string()),
        "a search without paths declares the repository: {whole}"
    );
    for (tool, arguments) in [
        (
            "code_review.search_code",
            json!({"query": "x", "paths": ["../outside"]}),
        ),
        ("code_review.diff_hunks", json!({"path": "../outside"})),
    ] {
        assert!(
            harness
                .prepare_raw(tool, &arguments, SESSION)
                .error
                .is_some(),
            "{tool} refuses paths outside the repository"
        );
    }

    std::fs::create_dir_all(root.join("docs/adr")).expect("dir");
    std::fs::write(root.join("docs/adr/.env"), "SECRET=1\n").expect("write");
    std::fs::write(root.join("docs/adr/001.md"), "Use buckets.\n").expect("write");
    harness.guide =
        Some(json!({"context_dirs": ["docs/adr"], "context_files": ["README.guide.md"]}));
    for tool in ["code_review.guide.start", "code_review.guide.plan"] {
        let operation = declared(&mut harness, tool, json!({}));
        for file in ["docs/adr/.env", "docs/adr/001.md", "README.guide.md"] {
            assert!(
                operation.contains(&root.join(file).display().to_string()),
                "{tool} declares {file}: {operation}"
            );
        }
    }
}

#[test]
fn blank_arguments_never_hide_the_paths_a_call_reads() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let secret = harness
        .fixture
        .root()
        .join("src/.env")
        .display()
        .to_string();
    let cited = json!([{"path": "src/.env", "side": "", "start_line": 1, "end_line": 1}]);
    for (tool, arguments) in [
        (
            "code_review.guide.write",
            json!({"guide_id": "g", "strict": "", "ops": [{"op": "put_section", "id": "s1",
            "citations": [{"path": "src/.env", "start_line": 1, "end_line": 3}]}]}),
        ),
        (
            "code_review.guide.write",
            json!({"guide_id": "g", "ops": [{"op": "put_section", "id": "s1", "citations": cited}]}),
        ),
        ("code_review.guide.check", json!({"citations": cited})),
        (
            "code_review.guide.check",
            json!({"section": {"id": "s1", "citations": cited}, "version": ""}),
        ),
        (
            "code_review.diff_hunks",
            json!({"path": "src/.env", "side": ""}),
        ),
        (
            "code_review.search_code",
            json!({"query": "x", "mode": "", "paths": ["src/.env"]}),
        ),
    ] {
        let operation =
            harness.prepare(tool, &arguments, SESSION).authorization[0].metadata["operation"]
                .to_string();
        assert!(
            operation.contains(&secret),
            "{tool} {arguments}: {operation}"
        );
    }
    for (tool, arguments) in [
        (
            "code_review.guide.write",
            json!({"guide_id": "g", "ops": [{"op": "no_such_op"}]}),
        ),
        (
            "code_review.diff_hunks",
            json!({"path": "src/.env", "side": "sideways"}),
        ),
    ] {
        assert!(
            harness
                .prepare_raw(tool, &arguments, SESSION)
                .error
                .is_some(),
            "{tool} {arguments}: unreadable arguments are refused, not declared as nothing"
        );
    }
}

#[test]
fn a_call_naming_more_paths_than_are_declared_is_refused() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let mut citations: Vec<Value> = (0..200)
        .map(|index| json!({"path": format!("src/f{index}.rs"), "start_line": 1, "end_line": 1}))
        .collect();
    let at_cap = json!({"guide_id": "g", "ops": [{"op": "put_section", "id": "s1", "citations": citations}]});
    assert!(
        harness
            .prepare_raw("code_review.guide.write", &at_cap, SESSION)
            .error
            .is_none(),
        "200 paths are declared"
    );
    citations.push(json!({"path": "src/.env", "start_line": 1, "end_line": 1}));
    let over = json!({"guide_id": "g", "ops": [{"op": "put_section", "id": "s1", "citations": citations}]});
    let refused = harness.prepare_raw("code_review.guide.write", &over, SESSION);
    assert!(
        refused.error.is_some(),
        "the 201st path is refused, not left undeclared"
    );
    let paths: Vec<String> = (0..201).map(|index| format!("src/f{index}.rs")).collect();
    assert!(
        harness
            .prepare_raw(
                "code_review.search_code",
                &json!({"query": "x", "paths": paths}),
                SESSION
            )
            .error
            .is_some()
    );

    let section: Vec<Value> = (0..101)
        .map(|_| json!({"path": "src/lib.rs", "start_line": 1, "end_line": 1}))
        .collect();
    let checked = harness.call(
        "code_review.guide.check",
        &json!({"section": {"id": "s1", "citations": section}}),
        SESSION,
    );
    assert!(
        checked.is_error && checked.output.contains("at most 100 citations"),
        "a section's citations count toward the check's cap: {}",
        checked.output
    );
}

#[test]
fn a_guide_is_started_written_read_checked_and_exported() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let (guide, path, line) = started(&mut harness);

    let read = harness.json(
        "code_review.guide.get",
        &json!({"include": ["outline", "bodies", "citations", "freshness", "versions"]}),
        SESSION,
    );
    assert_eq!(
        read["guide"]["guide_id"],
        guide.as_str(),
        "the only guide is read"
    );
    assert_eq!(
        read["version"]["origin"]["directions"],
        "focus on the first file"
    );
    let step = read["sections"]
        .as_array()
        .expect("sections")
        .iter()
        .find(|section| section["id"] == "s3.1")
        .expect("step");
    assert_eq!(step["body"], "The change starts here [[c1]].");
    assert_eq!(read["citations"]["c1"]["path"], path.as_str());
    assert_eq!(
        read["freshness"]["citations"]["c1"]["kind"], "fresh",
        "{read}"
    );
    assert_eq!(read["versions"].as_array().map(Vec::len), Some(1));

    let checked = harness.json(
        "code_review.guide.check",
        &json!({"citations": [
            {"path": path, "start_line": line, "end_line": line, "quote": "this text is nowhere"},
            {"path": "no/such/file.rs", "start_line": 1, "end_line": 1, "quote": "x"}
        ]}),
        SESSION,
    );
    assert_eq!(checked["citations"][0]["status"], "problem", "{checked}");
    assert_eq!(
        checked["citations"][1]["problems"][0]["code"],
        "path_not_found"
    );

    let linted = harness.json(
        "code_review.guide.check",
        &json!({"section": {"id": "s9", "kind": "risks", "title": "Risks", "body": "No risks found."}}),
        SESSION,
    );
    assert!(
        linted["section"]["lint"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["code"] == "boilerplate")),
        "{linted}"
    );

    harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [{"op": "set_status", "status": "complete"}]}),
        SESSION,
    );
    let markdown = harness.ok("code_review.guide.export", &json!({}), SESSION);
    assert!(markdown.starts_with("# Walkthrough · v1"), "{markdown}");
    assert!(
        markdown.contains("The change starts here [1]."),
        "{markdown}"
    );
    let head = harness.fixture.git(&["rev-parse", "HEAD"]);
    assert!(
        markdown.contains(&format!("1. `{path}:{line}` @ {}", &head.trim()[..7])),
        "{markdown}"
    );
    assert!(
        markdown.contains("_Not written yet._"),
        "planned sections say so: {markdown}"
    );

    let again = harness.json("code_review.guide.start", &json!({"copy": true}), SESSION);
    assert_eq!(
        again["version"], 2,
        "the scope's guide gets a new version: {again}"
    );
    assert_eq!(again["based_on"], 1);
    assert_eq!(
        again["outline"].as_array().map(Vec::len),
        Some(4),
        "a copy keeps sections"
    );
}

#[test]
fn an_operation_outside_the_grant_is_refused_and_nothing_is_written() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let (guide, _, _) = started(&mut harness);
    grant(
        &harness,
        SESSION,
        Some(GuideGrant {
            guide_id: guide.clone(),
            version: None,
            mode: GrantMode::Expand {
                section_id: "s3.1".to_owned(),
            },
        }),
    );
    let before = harness
        .store()
        .guide_version(&GetGuideVersionRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            guide_id: guide.clone(),
            version: None,
        })
        .expect("read")
        .version
        .expect("version");
    let refused = harness.call(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [
            {"op": "add_expansion", "under": "s3.1", "title": "Why"},
            {"op": "put_section", "id": "s1", "body": "Rewritten."}
        ]}),
        SESSION,
    );
    assert!(refused.is_error, "{}", refused.output);
    let body: Value = serde_json::from_str(&refused.output).expect("json");
    assert_eq!(body["written"], false);
    assert_eq!(body["errors"][0]["op_index"], 1);
    assert_eq!(body["errors"][0]["code"], "outside_grant");
    assert!(
        body["errors"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("s3.1")),
        "{body}"
    );
    let after = harness
        .store()
        .guide_version(&GetGuideVersionRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            guide_id: guide.clone(),
            version: None,
        })
        .expect("read")
        .version
        .expect("version");
    assert_eq!(after.revision, before.revision, "nothing was written");

    let expanded = harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [{"op": "add_expansion", "under": "s3.1", "title": "Why"}]}),
        SESSION,
    );
    assert_eq!(expanded["sections_written"][0], "s3.1.x1");

    let other = "22222222-2222-4333-8444-555555555555";
    harness.bind(other);
    let foreign = harness.call(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [{"op": "put_section", "id": "s1", "body": "x"}]}),
        other,
    );
    assert!(
        foreign.is_error,
        "a session without a grant may not write another's version"
    );
    assert!(
        foreign.output.contains("outside_grant"),
        "{}",
        foreign.output
    );
    let refused = harness.call(
        "code_review.guide.start",
        &json!({"mode": "resume", "guide_id": guide}),
        SESSION,
    );
    assert!(
        refused.is_error && refused.output.contains("outside_grant"),
        "{}",
        refused.output
    );
}

#[test]
fn citation_problems_never_refuse_a_write_and_a_recite_fixes_just_those_citations() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let (guide, path, line) = started(&mut harness);
    let text = line_text(&harness, &path, line);
    // `strict` is no longer honored as a refusal: the sections are written either way.
    let written = harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "strict": true, "ops": [
            {"op": "put_section", "id": "s2", "body": "Fine."},
            {"op": "put_section", "id": "s3.1", "body": "Here [[1]], and there [[2]].", "citations": [
                {"path": path, "start_line": line, "end_line": line, "quote": text},
                {"id": "bad", "path": path, "start_line": line, "end_line": line, "quote": "not at these lines anywhere"}
            ]}
        ]}),
        SESSION,
    );
    assert_eq!(written["written"], true, "{written}");
    assert_eq!(
        written["sections_written"],
        json!(["s2", "s3.1"]),
        "{written}"
    );
    let citations = written["citations"].as_array().expect("citations");
    assert_eq!(citations[0]["status"], "verified");
    assert!(
        citations[0].get("problems").is_none(),
        "verified ones are brief"
    );
    assert_eq!(citations[1]["id"], "bad");
    assert_eq!(citations[1]["status"], "problem");
    assert!(citations[1]["problems"].is_array(), "{written}");
    let fix = written["fix"].as_str().expect("fix");
    assert!(fix.contains("bad") && fix.contains("recite"), "{fix}");

    // The follow-up rechecks only that citation, by id; the section keeps citing it.
    let recited = harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [
            {"op": "recite", "citations": [
                {"id": "bad", "path": path, "start_line": line, "end_line": line, "quote": text}
            ]}
        ]}),
        SESSION,
    );
    assert_eq!(recited["citations"][0]["id"], "bad", "{recited}");
    assert_eq!(recited["citations"][0]["status"], "verified", "{recited}");
    assert!(recited.get("fix").is_none(), "{recited}");
    let version = harness
        .store()
        .guide_version(&GetGuideVersionRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            guide_id: guide,
            version: None,
        })
        .expect("read")
        .version
        .expect("version")
        .version;
    assert!(version.citations["bad"].verification.is_verified());
    assert_eq!(
        version.section("s3.1").expect("s3.1").citations.len(),
        2,
        "sections stay as they are"
    );
}

#[test]
fn guide_reads_are_bounded_and_name_what_was_cut() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let started = harness.json("code_review.guide.start", &json!({}), SESSION);
    let guide = started["guide_id"].as_str().expect("id").to_owned();
    let body = "word ".repeat(3_000);
    for batch in 0..4 {
        let ops: Vec<Value> = (0..10)
            .map(|n| json!({"op": "put_section", "id": format!("s{batch}_{n}"), "kind": "note", "title": "Note", "body": &body}))
            .collect();
        harness.json(
            "code_review.guide.write",
            &json!({"guide_id": guide, "ops": ops}),
            SESSION,
        );
    }
    let output = harness.ok("code_review.guide.get", &json!({}), SESSION);
    assert!(output.len() <= 128 * 1024, "{}", output.len());
    let read: Value = serde_json::from_str(&output).expect("whole JSON, cut by section");
    let cut = read["cut"][0].as_str().expect("named cut");
    assert!(
        cut.starts_with("bodies of ") && cut.contains("s3_9"),
        "{cut}"
    );
    assert_eq!(
        read["sections"].as_array().map(Vec::len),
        Some(40),
        "the outline is whole"
    );
    let one = harness.json(
        "code_review.guide.get",
        &json!({"sections": ["s3_9"]}),
        SESSION,
    );
    assert!(one.get("cut").is_none(), "{one}");
}

#[test]
fn plan_gives_one_agent_for_a_small_review_and_areas_for_a_large_multi_package_one() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let small = harness.json("code_review.guide.plan", &json!({}), SESSION);
    assert_eq!(small["plan"]["strategy"], "single", "{small}");
    assert_eq!(
        small["template"]["required_sections"],
        json!([
            "purpose",
            "before_after",
            "how_it_works",
            "key_concepts",
            "scope",
            "reading_order"
        ])
    );

    let fixture = GitFixture::empty();
    let write = |path: &str, lines: usize, salt: &str| {
        let full = fixture.root().join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("dir");
        let text = (0..lines).fold(String::new(), |mut text, n| {
            use std::fmt::Write as _;
            let _ = writeln!(text, "line {n} {salt}");
            text
        });
        std::fs::write(full, text).expect("write");
    };
    for package in ["crates/net", "crates/store", "web"] {
        let manifest = if package == "web" {
            "package.json"
        } else {
            "Cargo.toml"
        };
        write(&format!("{package}/{manifest}"), 1, "manifest");
        for n in 0..20 {
            write(&format!("{package}/src/m{n}.rs"), 40, "old");
        }
    }
    fixture.run(&["add", "."]);
    fixture.run(&["commit", "-q", "-m", "base"]);
    for package in ["crates/net", "crates/store", "web"] {
        for n in 0..20 {
            write(&format!("{package}/src/m{n}.rs"), 40, "new");
        }
    }
    fixture.run(&["commit", "-q", "-am", "change"]);
    let mut large = Harness::with_fixture(fixture);
    large.bind(SESSION);
    let plan = large.json("code_review.guide.plan", &json!({}), SESSION);
    assert_eq!(plan["plan"]["strategy"], "areas", "{plan}");
    let areas: Vec<&str> = plan["plan"]["areas"]
        .as_array()
        .expect("areas")
        .iter()
        .filter_map(|area| area["area_id"].as_str())
        .collect();
    assert_eq!(areas, ["crates/net", "crates/store", "web"]);
    let single = large.json(
        "code_review.guide.plan",
        &json!({"strategy": "single"}),
        SESSION,
    );
    assert_eq!(single["plan"]["strategy"], "single");
}

#[test]
fn code_is_searched_and_read_at_the_reviews_revisions() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let path = GitFixture::modified_path(0);
    let line = harness.added_line(&path);
    let quote = line_text(&harness, &path, line);
    let found = harness.json(
        "code_review.search_code",
        &json!({"query": quote.trim(), "paths": ["src/**"]}),
        SESSION,
    );
    let hit = found["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .find(|hit| hit["path"] == path.as_str() && hit["line"] == line)
        .unwrap_or_else(|| panic!("{found}"));
    assert_eq!(hit["in_review"], true);
    assert_eq!(hit["relation"], "changed");

    let bad = harness.call(
        "code_review.search_code",
        &json!({"query": "a b", "mode": "symbol"}),
        SESSION,
    );
    assert!(
        bad.is_error && bad.output.contains("identifier"),
        "{}",
        bad.output
    );

    let hunks = harness.ok(
        "code_review.diff_hunks",
        &json!({"path": path, "start_line": line, "end_line": line}),
        SESSION,
    );
    assert!(hunks.contains("@@ -"), "{hunks}");
    assert!(hunks.contains(quote.trim()), "{hunks}");
    let none = harness.ok(
        "code_review.diff_hunks",
        &json!({"path": path, "start_line": 100_000, "end_line": 100_001}),
        SESSION,
    );
    assert!(none.contains("no hunk overlaps"), "{none}");

    let related = harness.json("code_review.related_files", &json!({"path": path}), SESSION);
    assert_eq!(related["path"], path.as_str(), "{related}");

    let base = harness.fixture.git(&["rev-parse", "HEAD~1"]);
    let older = harness.ok(
        "code_review.file_content",
        &json!({"path": path, "revision": &base.trim()[..10], "start_line": 1, "count": 1}),
        SESSION,
    );
    assert!(older.contains(&format!("{path} at")), "{older}");
    let unknown = harness.call(
        "code_review.file_content",
        &json!({"path": path, "revision": "deadbeefdeadbeef"}),
        SESSION,
    );
    assert!(
        unknown.is_error && unknown.output.contains("not a version"),
        "{}",
        unknown.output
    );
}

/// Version `number` of `guide`, as stored.
fn stored_version(
    harness: &Harness,
    guide: &str,
    number: Option<u32>,
) -> bcode_code_review_models::GuideVersionRecord {
    harness
        .store()
        .guide_version(&GetGuideVersionRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            guide_id: guide.to_owned(),
            version: number,
        })
        .expect("read")
        .version
        .expect("version")
}

/// The refusal code of a call that failed.
fn refusal(harness: &mut Harness, tool: &str, arguments: &Value, session: &str) -> String {
    let response = harness.call(tool, arguments, session);
    assert!(response.is_error, "{tool} {arguments}: {}", response.output);
    response.output
}

#[test]
fn a_review_named_by_id_is_written_under_the_sessions_grant() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let review = harness.json(
        "code_review.create_review",
        &json!({"sources": [{"kind": "last_commit"}]}),
        SESSION,
    )["review"]["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let started = harness.json(
        "code_review.guide.start",
        &json!({"review": review, "outline": [
            {"id": "s1", "kind": "purpose", "title": "Purpose"},
            {"id": "s2", "kind": "scope", "title": "Scope"}
        ]}),
        SESSION,
    );
    let guide = started["guide_id"].as_str().expect("guide").to_owned();
    harness.json(
        "code_review.guide.write",
        &json!({"review": review, "guide_id": guide, "ops": [{"op": "set_status", "status": "complete"}]}),
        SESSION,
    );
    grant(
        &harness,
        SESSION,
        Some(GuideGrant {
            guide_id: guide.clone(),
            version: None,
            mode: GrantMode::Expand {
                section_id: "s2".to_owned(),
            },
        }),
    );
    let before = stored_version(&harness, &guide, None);
    for (tool, arguments) in [
        (
            "code_review.guide.start",
            json!({"review": review, "guide_id": guide, "mode": "resume"}),
        ),
        (
            "code_review.guide.start",
            json!({"review": review, "guide_id": guide, "mode": "new_version"}),
        ),
        (
            "code_review.guide.write",
            json!({"review": review, "guide_id": guide, "ops": [{"op": "put_section", "id": "s1", "body": "Rewritten."}]}),
        ),
    ] {
        let output = refusal(&mut harness, tool, &arguments, SESSION);
        assert!(output.contains("outside_grant"), "{tool}: {output}");
    }
    let after = stored_version(&harness, &guide, None);
    assert_eq!(after.revision, before.revision, "nothing was written");
    assert_eq!(after.version.status.as_str(), "complete");
    let expanded = harness.json(
        "code_review.guide.write",
        &json!({"review": review, "guide_id": guide, "ops": [{"op": "add_expansion", "under": "s2", "title": "Why"}]}),
        SESSION,
    );
    assert_eq!(expanded["written"], true, "{expanded}");

    let output = refusal(
        &mut harness,
        "code_review.guide.start",
        &json!({"title": "Another"}),
        SESSION,
    );
    assert!(
        output.contains("outside_grant"),
        "a granted session starts no other guide: {output}"
    );
}

#[test]
fn resuming_takes_over_only_versions_the_session_may_write() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let (guide, _, _) = started(&mut harness);
    let second = harness.json(
        "code_review.guide.start",
        &json!({"guide_id": guide, "mode": "new_version", "copy": true}),
        SESSION,
    );
    assert_eq!(second["version"], 2);

    grant(
        &harness,
        SESSION,
        Some(GuideGrant {
            guide_id: guide.clone(),
            version: Some(1),
            mode: GrantMode::Generate,
        }),
    );
    for arguments in [
        json!({"guide_id": guide, "mode": "resume", "version": 2}),
        json!({"guide_id": guide, "mode": "new_version"}),
    ] {
        let output = refusal(&mut harness, "code_review.guide.start", &arguments, SESSION);
        assert!(output.contains("version 1"), "{arguments}: {output}");
    }
    let resumed = harness.json(
        "code_review.guide.start",
        &json!({"guide_id": guide, "mode": "resume", "version": 1}),
        SESSION,
    );
    assert_eq!(resumed["version"], 1, "{resumed}");
    assert_eq!(
        stored_version(&harness, &guide, Some(2))
            .version
            .status
            .as_str(),
        "generating",
        "the version the grant does not name is left to its writer"
    );
    grant(&harness, SESSION, None);

    let other = "22222222-2222-4333-8444-555555555555";
    harness.bind(other);
    let resume = json!({"guide_id": guide, "mode": "resume", "version": 2});
    let output = refusal(&mut harness, "code_review.guide.start", &resume, other);
    assert!(
        output.contains("in_use"),
        "a version being written is not taken over: {output}"
    );
    harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "version": 2, "ops": [{"op": "set_status", "status": "complete"}]}),
        SESSION,
    );
    let output = refusal(&mut harness, "code_review.guide.start", &resume, other);
    assert!(
        output.contains("new_version"),
        "a complete version of another conversation is not reopened: {output}"
    );
    harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "version": 2, "ops": [{"op": "set_status", "status": "failed"}]}),
        SESSION,
    );
    let taken = harness.json("code_review.guide.start", &resume, other);
    assert_eq!(
        taken["status"], "generating",
        "a failed version is resumed: {taken}"
    );
    assert_eq!(
        stored_version(&harness, &guide, Some(2))
            .version
            .origin
            .session_id
            .as_deref(),
        Some(other)
    );
    let output = refusal(&mut harness, "code_review.guide.start", &resume, SESSION);
    assert!(output.contains("in_use"), "{output}");
    harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "version": 2, "ops": [{"op": "set_status", "status": "cancelled"}]}),
        other,
    );
    let back = harness.json("code_review.guide.start", &resume, SESSION);
    assert_eq!(back["version"], 2, "a stopped version is resumed: {back}");
}

#[test]
fn a_citation_heavy_guide_reads_as_whole_json_within_the_output_bound() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let started = harness.json("code_review.guide.start", &json!({}), SESSION);
    let guide = started["guide_id"].as_str().expect("id").to_owned();
    let path = GitFixture::modified_path(0);
    harness
        .store()
        .update_guide_version(
            harness.fixture.root(),
            guide,
            None,
            None,
            move |version| -> Result<(), String> {
                for index in 0..1_000u32 {
                    let id = format!("c{index}");
                    version.citations.insert(
                        id.clone(),
                        bcode_code_review_models::Citation {
                            id,
                            source_id: None,
                            path: path.clone(),
                            side: bcode_code_review_models::ReviewLineSide::New,
                            lines: bcode_code_review_models::ReviewLineInterval {
                                start: index + 1,
                                end: index + 1,
                            },
                            revision: bcode_code_review_models::RevisionRef::WorkingTree,
                            blob_oid: None,
                            quote_hash: "0".repeat(64),
                            excerpt: "{ \"nested\": [1, 2, 3] }\n".repeat(15),
                            relation: bcode_code_review_models::CitationRelation::Changed,
                            verification: bcode_code_review_models::Verification::Unverified,
                        },
                    );
                }
                version.outline = (0..200u32)
                    .map(|index| bcode_code_review_models::Section {
                        id: format!("s{index}"),
                        kind: bcode_code_review_models::SectionKind::Note,
                        title: "t".repeat(1_000),
                        body: "b".repeat(100),
                        findings: Vec::new(),
                        citations: (0..5).map(|n| format!("c{}", index * 5 + n)).collect(),
                        children: Vec::new(),
                        state: bcode_code_review_models::SectionState::Written,
                        refreshed_from: None,
                        body_format: bcode_code_review_models::BodyFormat::Markdown,
                        parts: Vec::new(),
                        checks: Vec::new(),
                    })
                    .collect();
                Ok(())
            },
        )
        .expect("store")
        .expect("written");
    for include in [
        json!([
            "outline",
            "bodies",
            "citations",
            "freshness",
            "versions",
            "marks"
        ]),
        json!(["citations"]),
        json!(["outline"]),
    ] {
        let output = harness.ok(
            "code_review.guide.get",
            &json!({"include": include}),
            SESSION,
        );
        assert!(
            output.len() <= 120 * 1024,
            "{include}: {} bytes",
            output.len()
        );
        let read: Value = serde_json::from_str(&output)
            .unwrap_or_else(|error| panic!("{include}: whole JSON: {error}"));
        assert_eq!(
            read["version"]["version"], 1,
            "{include}: the version is kept"
        );
        let cut = read["cut"].as_array().expect("named cut");
        assert!(
            cut.iter()
                .all(|note| note.as_str().is_some_and(|note| note.len() < 1_024)),
            "{include}: cut notes stay short: {cut:?}"
        );
    }
}

#[test]
fn fan_out_children_write_only_their_area_and_synthesis_reuses_their_citation_ids() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let (guide, path, line) = started(&mut harness);
    let quote = line_text(&harness, &path, line);
    let store = harness.store();
    let repo = harness.fixture.root().to_path_buf();
    store
        .update_guide_version(
            &repo,
            guide.clone(),
            None,
            None,
            |version: &mut bcode_code_review_models::GuideVersion| -> Result<(), ()> {
                version.generation = Some(bcode_code_review_models::GenerationState::default());
                Ok(())
            },
        )
        .expect("update")
        .expect("updated");
    let child = "33333333-3333-4333-8444-555555555555";
    harness.bind(child);
    grant(
        &harness,
        child,
        Some(GuideGrant {
            guide_id: guide.clone(),
            version: Some(1),
            mode: GrantMode::Area {
                area_id: "crates/net".to_owned(),
            },
        }),
    );
    let section = harness.call(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [{"op": "put_section", "id": "s1", "body": "x"}]}),
        child,
    );
    assert!(section.is_error, "an area child may not write the version");
    let other_area = harness.call(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [{"op": "area_result", "area_id": "crates/db", "sections": []}]}),
        child,
    );
    assert!(
        other_area.is_error,
        "an area child may not write another area"
    );
    let area = harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [{"op": "area_result", "area_id": "crates/net", "sections": [
            {"id": "a1", "kind": "step", "title": "Net", "body": "Retries [[1]].",
             "citations": [{"path": path, "start_line": line, "end_line": line, "quote": quote}]}
        ]}]}),
        child,
    );
    let id = area["citations"][0]["id"].as_str().expect("id").to_owned();
    assert!(
        id.strip_prefix("crates-net-")
            .and_then(|rest| rest.split_once('.'))
            .is_some_and(|(hash, local)| hash.len() == 8 && local == "c1"),
        "{area}"
    );

    let synthesized = harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [
            {"op": "put_section", "id": "s2", "body": format!("Covers the network [[{id}]]."), "citations": [id]}
        ]}),
        SESSION,
    );
    assert_eq!(synthesized["written"], true, "{synthesized}");
    let version = store
        .guide_version(&GetGuideVersionRequest {
            repo_path: repo,
            guide_id: guide,
            version: None,
        })
        .expect("read")
        .version
        .expect("version")
        .version;
    let reused = version.citations.get(&id).expect("the area's citation");
    assert_eq!(reused.lines.start, line);
    assert_eq!(
        version
            .section("s2")
            .map(|section| section.citations.clone()),
        Some(vec![id])
    );
}

#[test]
fn a_layer_child_of_a_second_fan_out_writes_the_current_version_it_is_granted() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let (guide, _, _) = started(&mut harness);
    let second = harness.json(
        "code_review.guide.start",
        &json!({"guide_id": guide, "mode": "new_version"}),
        SESSION,
    );
    assert_eq!(second["version"], 2);

    // The layer's child follows the guide's current version, as a fan-out by layer grants it.
    let child = "33333333-3333-4333-8444-555555555555";
    harness.bind(child);
    grant(
        &harness,
        child,
        Some(GuideGrant {
            guide_id: guide.clone(),
            version: None,
            mode: GrantMode::Generate,
        }),
    );
    let written = harness.json(
        "code_review.guide.write",
        &json!({"guide_id": guide, "ops": [{"op": "set_status", "status": "complete"}]}),
        child,
    );
    assert_eq!(written["written"], true, "{written}");
    assert_eq!(written["version"], 2, "{written}");
    let output = refusal(
        &mut harness,
        "code_review.guide.write",
        &json!({"guide_id": guide, "version": 1, "ops": [{"op": "set_status", "status": "complete"}]}),
        child,
    );
    assert!(output.contains("version 2"), "{output}");
}

#[test]
fn a_citation_in_a_series_member_the_view_leaves_out_is_assessed_not_gone() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let (review, source_id) = super::commits_review(&mut harness, &["HEAD~1", "HEAD"], |_| {});
    let head = harness
        .fixture
        .git(&["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    let member = bcode_code_review_models::ReviewGroupKey::Member {
        source_id,
        member: head,
    }
    .selector();
    let path = GitFixture::modified_path(0);
    let line = harness.added_line(&path);
    let quote = line_text(&harness, &path, line);
    let started = harness.json(
        "code_review.guide.start",
        &json!({"review": review, "outline": [
            {"id": "s1", "kind": "purpose", "title": "Purpose"}
        ]}),
        SESSION,
    );
    let guide = started["guide_id"].as_str().expect("guide").to_owned();
    let written = harness.json(
        "code_review.guide.write",
        &json!({"review": review, "guide_id": guide, "ops": [
            {"op": "put_section", "id": "s1", "body": "The newest commit [[1]].",
             "citations": [{"path": path, "start_line": line, "end_line": line, "quote": quote, "source": member}]}
        ]}),
        SESSION,
    );
    assert_eq!(written["citations"][0]["status"], "verified", "{written}");
    let read = harness.json(
        "code_review.guide.get",
        &json!({"review": review, "guide_id": guide, "include": ["citations", "freshness"]}),
        SESSION,
    );
    assert_eq!(
        read["citations"]["c1"]["source_id"],
        member.as_str(),
        "{read}"
    );
    assert_eq!(
        read["freshness"]["citations"]["c1"]["kind"], "fresh",
        "{read}"
    );
}

#[test]
fn several_guides_read_in_one_call_and_their_citations_are_reused_by_id() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let (parent, path, line) = started(&mut harness);
    // A guide under it (as a stack guide's layer guide is), written by the same session.
    let summary = harness.json("code_review.summary", &json!({}), SESSION);
    let layer = summary["sources"][0]["id"]
        .as_str()
        .expect("source")
        .to_owned();
    let store = harness.store();
    let data = bcode_code_review::ReviewData::default();
    let mut tools = bcode_code_review::assistant::ReviewTools::new(&data, &store);
    let review = tools
        .open(
            harness.fixture.root(),
            &bcode_code_review::assistant::ReviewRef::Session(SESSION.to_owned()),
        )
        .expect("bound review");
    let child = tools
        .guide_start(
            &review,
            Some(SESSION),
            &bcode_code_review::assistant::guide::GuideStart {
                scope: Some(bcode_code_review::assistant::guide::ScopeInput {
                    kind: Some("layer".to_owned()),
                    layer: Some(layer),
                    baseline: None,
                }),
                title: Some("Layer".to_owned()),
                parent_guide_id: Some(parent.clone()),
                ..bcode_code_review::assistant::guide::GuideStart::default()
            },
            &bcode_code_review::guide::config::GuideConfig::default(),
            &bcode_code_review::assistant::guide::DeclaredContext::default(),
        )
        .expect("child guide")["guide_id"]
        .as_str()
        .expect("id")
        .to_owned();
    let quote = line_text(&harness, &path, line);
    harness.json(
        "code_review.guide.write",
        &json!({"guide_id": child, "ops": [
            {"op": "put_section", "id": "s1", "kind": "purpose", "title": "Purpose", "body": "Adds it [[1]].",
             "citations": [{"path": path, "start_line": line, "end_line": line, "quote": quote}]}
        ]}),
        SESSION,
    );

    let read = harness.json(
        "code_review.guide.get",
        &json!({"guide_ids": [parent, child, "g-missing"]}),
        SESSION,
    );
    let guides = read["guides"].as_array().expect("guides");
    assert_eq!(guides.len(), 3, "{read}");
    assert_eq!(guides[1]["guide_id"], child.as_str());
    assert_eq!(guides[1]["sections"][0]["body"], "Adds it [[c1]].");
    let qualified = format!("{child}.c1");
    assert_eq!(
        guides[1]["citations"][0]["id"],
        qualified.as_str(),
        "{read}"
    );
    assert_eq!(guides[1]["citations"][0]["verified"], true);
    assert!(guides[2]["error"].is_string());

    // The parent cites the child's citation by its qualified id; it is copied as checked.
    let written = harness.json(
        "code_review.guide.write",
        &json!({"guide_id": parent, "ops": [
            {"op": "put_section", "id": "s2", "body": format!("See [[{qualified}]]."), "citations": [qualified]}
        ]}),
        SESSION,
    );
    assert_eq!(written["written"], true, "{written}");
    let version = harness
        .store()
        .guide_version(&GetGuideVersionRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            guide_id: parent,
            version: None,
        })
        .expect("read")
        .version
        .expect("version")
        .version;
    let copied = &version.citations[&qualified];
    assert!(copied.verification.is_verified());
    assert_eq!(copied.lines.start, line);
}

#[test]
fn a_layers_files_are_listed_with_source_and_member_reads_as_source_when_attached() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let all = harness.json("code_review.list_files", &json!({}), SESSION);
    let files = all["files"].as_array().expect("files");
    let source = files
        .iter()
        .find_map(|file| file["source"].as_str())
        .map(str::to_owned);
    let Some(source) = source else {
        // A review of one group: the filter names it all the same.
        let summary = harness.json("code_review.summary", &json!({}), SESSION);
        let selector = summary["sources"][0]["selector"]
            .as_str()
            .expect("selector");
        let one = harness.json(
            "code_review.list_files",
            &json!({"source": selector}),
            SESSION,
        );
        assert_eq!(one["files"], all["files"]);
        let member = harness.json(
            "code_review.list_files",
            &json!({"series_view": "one_member", "member": selector}),
            SESSION,
        );
        assert_eq!(member["files"], all["files"], "{member}");
        return;
    };
    let one = harness.json(
        "code_review.list_files",
        &json!({"source": source}),
        SESSION,
    );
    assert!(
        one["files"]
            .as_array()
            .expect("files")
            .iter()
            .all(|file| file["source"].as_str().is_none_or(|s| s == source)),
        "{one}"
    );
    let unknown = harness.call(
        "code_review.list_files",
        &json!({"source": "no-such-group"}),
        SESSION,
    );
    assert!(unknown.is_error, "{}", unknown.output);
}
