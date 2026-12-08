use std::collections::BTreeSet;

use bcode_feedback_models::{
    AgentReport, FeedbackId, FeedbackStatus, Fingerprint, MAX_ADJUDICATION_CANDIDATES,
    MAX_FINGERPRINT_BYTES, Matcher, ReportPolicy, validate_signals,
};

use super::calibration::{self, NOW_MS};
use super::fixtures::PAIRS;
use super::{
    Candidate, Features, Learned, MAX_CANDIDATE_TEXT_BYTES, MAX_CANDIDATES,
    MAX_ENTITY_SIGNATURE_BYTES, Outcome, Scored, canonical_fingerprint, decide, item_features,
    normalize_area, report_features,
};

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

fn report(title: &str, what: &str) -> AgentReport {
    AgentReport {
        app: "bcode".into(),
        title: title.into(),
        what_happened: what.into(),
        expected: None,
        impact: None,
        evidence: None,
        area: None,
        fingerprint: None,
    }
}

fn with(report: AgentReport, evidence: Option<&str>, area: Option<&str>) -> AgentReport {
    AgentReport {
        evidence: evidence.map(str::to_owned),
        area: area.map(str::to_owned),
        ..report
    }
}

fn canonical(hint: Option<&str>, report: &AgentReport) -> Option<String> {
    canonical_fingerprint(hint, report).map(|fingerprint| fingerprint.to_string())
}

fn plain() -> AgentReport {
    report("Something went wrong", "It did not work as described.")
}

fn fp(value: &str) -> Fingerprint {
    value.parse().expect("fingerprint")
}

/// Features of the text, with the given fingerprint.
fn text_features(text: &str, fingerprint: Option<&str>) -> Features {
    item_features("bcode", text, None, None, fingerprint.map(fp))
}

fn candidate(id: u64, features: Features) -> Candidate {
    Candidate {
        id: FeedbackId(id),
        status: FeedbackStatus::Open,
        last_active_ms: NOW_MS,
        features,
    }
}

fn decide_default(report: &Features, candidates: &[Candidate]) -> Outcome {
    decide(
        report,
        candidates,
        &Learned::default(),
        &ReportPolicy::default(),
        NOW_MS,
    )
}

/// The scored entry for item 1 whatever the outcome.
fn scored_one(report: &Features, candidates: &[Candidate], policy: &ReportPolicy) -> Scored {
    let outcome = decide(report, candidates, &Learned::default(), policy, NOW_MS);
    match outcome {
        Outcome::Attach(scored) | Outcome::New(Some(scored)) => scored,
        Outcome::Review(list) => list.into_iter().next().expect("shortlist"),
        Outcome::New(None) => panic!("no candidate scored"),
    }
}

/// A policy that never attaches or files new, so every score is visible.
const fn observing() -> ReportPolicy {
    ReportPolicy {
        max_new_per_session: 3,
        max_new_per_day: 20,
        attach_threshold: 1000,
        review_threshold: 0,
        audit_sample: 0,
    }
}

fn score_of(report: &Features, other: &Features) -> Scored {
    scored_one(report, &[candidate(1, other.clone())], &observing())
}

fn has_signal(scored: &Scored, prefix: &str) -> bool {
    scored
        .signals
        .iter()
        .any(|signal| signal.starts_with(prefix))
}

// Canonical fingerprints.

#[test]
fn dedup_canonical_fingerprints_round_trip_unchanged() {
    for value in [
        "tool_error:shell.run:panic",
        "tool_unavailable:page_create",
        "plugin_load_failed:bcode.page",
        "docs_mismatch:docs/tui-rendering.md",
    ] {
        assert_eq!(canonical(Some(value), &plain()).as_deref(), Some(value));
    }
}

#[test]
fn dedup_kind_synonyms_map_into_the_vocabulary() {
    let cases = [
        ("missing_tool: page_create", "tool_unavailable:page_create"),
        ("tool_missing page_create", "tool_unavailable:page_create"),
        (
            "unavailable_tool/page_create",
            "tool_unavailable:page_create",
        ),
        ("schema: page_update", "schema_rejected:page_update"),
        ("invalid_args page_update", "schema_rejected:page_update"),
        (
            "truncated filesystem.read",
            "output_truncated:filesystem.read",
        ),
        (
            "permission: feedback.note",
            "permission_friction:feedback.note",
        ),
        (
            "permissions feedback.note",
            "permission_friction:feedback.note",
        ),
        ("docs: --no-sandbox", "docs_mismatch:--no-sandbox"),
        ("doc_mismatch --no-sandbox", "docs_mismatch:--no-sandbox"),
        ("confusing: page_list", "confusing_output:page_list"),
        ("tool_failure shell.run", "tool_error:shell.run"),
        (
            "plugin_failed_to_load bcode.page",
            "plugin_load_failed:bcode.page",
        ),
    ];
    for (hint, expected) in cases {
        assert_eq!(
            canonical(Some(hint), &plain()).as_deref(),
            Some(expected),
            "{hint}"
        );
    }
}

#[test]
fn dedup_hints_ignore_case_dashes_and_separators() {
    for hint in [
        "TOOL_UNAVAILABLE:page_create",
        "Tool-Unavailable: page_create",
        "tool unavailable page_create",
        "tool_unavailable / page_create",
        "tool_unavailable=page_create",
        "  tool_unavailable :  Page_Create  ",
        "tool_unavailable: `page_create`",
        "tool_unavailable: the page_create tool",
    ] {
        assert_eq!(
            canonical(Some(hint), &plain()).as_deref(),
            Some("tool_unavailable:page_create"),
            "{hint}"
        );
    }
}

#[test]
fn dedup_subjects_keep_only_the_fingerprint_alphabet() {
    assert_eq!(
        canonical(Some("docs_mismatch: Docs/TUI Rendering.md!!"), &plain()).as_deref(),
        Some("docs_mismatch:docs/tui_rendering.md")
    );
    assert_eq!(
        canonical(Some("workaround: cargo fmt after page_update"), &plain()).as_deref(),
        Some("workaround:cargo_fmt_after_page_update")
    );
    let long = format!("docs_mismatch: {}", "word ".repeat(60));
    let bounded = canonical_fingerprint(Some(&long), &plain()).expect("bounded");
    assert!(bounded.to_string().len() <= MAX_FINGERPRINT_BYTES);
    assert!(!bounded.subject.ends_with('_'));
}

#[test]
fn dedup_unusable_hints_map_to_nothing() {
    for hint in [
        "",
        "   ",
        "something weird happened",
        "unknown_kind:x",
        "!!!",
    ] {
        assert_eq!(canonical(Some(hint), &plain()), None, "{hint:?}");
    }
    assert_eq!(canonical(None, &plain()), None);
}

#[test]
fn dedup_kind_only_hints_take_a_single_named_tool_from_the_text() {
    let one = report(
        "Missing tool",
        "The prompt mentions `page_create` but I cannot call it.",
    );
    assert_eq!(
        canonical(Some("tool_unavailable"), &one).as_deref(),
        Some("tool_unavailable:page_create")
    );
    let two = report(
        "Missing tools",
        "The prompt mentions `page_create` and `page_update` but I cannot call them.",
    );
    assert_eq!(canonical(Some("tool_unavailable"), &two), None);
    let plugin = report("Load failure", "bcode.page did not load.");
    assert_eq!(
        canonical(Some("plugin_load_failed"), &plugin).as_deref(),
        Some("plugin_load_failed:bcode.page")
    );
}

#[test]
fn dedup_kind_only_hints_of_vague_kinds_map_to_nothing() {
    let report = with(
        report("Output cut", "filesystem.read output was truncated."),
        None,
        Some("tools"),
    );
    for hint in [
        "truncated",
        "workaround",
        "docs",
        "permissions",
        "confusing",
    ] {
        assert_eq!(canonical(Some(hint), &report), None, "{hint}");
    }
}

#[test]
fn dedup_unavailable_tools_are_inferred_from_text() {
    for (title, what) in [
        ("Missing", "`web_fetch` wasn't in the tool list."),
        (
            "Missing",
            "I tried the web_fetch tool but it is not offered here.",
        ),
        (
            "Unknown tool",
            "The model called web_fetch and got unknown tool.",
        ),
        (
            "Missing tool",
            "web_fetch is not available in this profile.",
        ),
    ] {
        assert_eq!(
            canonical(None, &report(title, what)).as_deref(),
            Some("tool_unavailable:web_fetch"),
            "{what}"
        );
    }
}

#[test]
fn dedup_inference_needs_one_tool_and_unavailability_language() {
    let two = report(
        "Missing",
        "Neither `web_fetch` nor `page_create` was offered; both not available.",
    );
    assert_eq!(canonical(None, &two), None);
    let no_language = report("Slow", "`web_fetch` took ten seconds per page.");
    assert_eq!(canonical(None, &no_language), None);
    let plain_words = report("Missing", "The search tool is not available.");
    assert_eq!(canonical(None, &plain_words), None);
}

#[test]
fn dedup_vague_kinds_are_never_inferred_from_text() {
    for what in [
        "filesystem.read output was truncated at 2000 lines.",
        "Each call to feedback.note asks for permission.",
        "docs/agents.md mentions a flag that does not exist.",
        "page_list output is confusing.",
    ] {
        assert_eq!(canonical(None, &report("Problem", what)), None, "{what}");
    }
}

#[test]
fn dedup_unrecognized_hints_fall_back_to_inference() {
    let report = report("Missing", "`web_fetch` wasn't in the tool list.");
    assert_eq!(
        canonical(Some("bad hint"), &report).as_deref(),
        Some("tool_unavailable:web_fetch")
    );
}

// Entities.

fn entities_of(text: &str) -> super::Entities {
    text_features(text, None).entities
}

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn dedup_tools_come_from_quotes_context_and_known_shapes() {
    let entities = entities_of(
        "Called `page_create`, then the grep_files tool, then shell.run, and the \"git\" tool.",
    );
    assert_eq!(
        entities.tools,
        set(&["git", "grep_files", "page_create", "shell.run"])
    );
}

#[test]
fn dedup_plain_words_are_not_tools() {
    let entities = entities_of(
        "The search tool was slow. I used the read tool and a list of words like item_text.",
    );
    assert!(entities.tools.is_empty(), "{:?}", entities.tools);
}

#[test]
fn dedup_plugin_ids_are_extracted() {
    let entities = entities_of("bcode.page loaded but bcode.feedback did not.");
    assert_eq!(entities.plugins, set(&["bcode.feedback", "bcode.page"]));
    assert!(entities.tools.is_empty());
}

#[test]
fn dedup_paths_are_normalized_across_checkouts() {
    for path in [
        "/home/alice/bcode/packages/page/src/render.rs:41:5",
        "/Users/bob/work/bcode/packages/page/src/render.rs",
        "./packages/page/src/render.rs:12",
        "~/src/bcode/packages/page/src/render.rs",
        "/hdd/GitHub/wt-bcode/agent-feedback/packages/page/src/render.rs",
        "packages/page/src/render.RS",
    ] {
        assert_eq!(
            entities_of(&format!("Failed in {path}.")).paths,
            set(&["packages/page/src/render.rs"]),
            "{path}"
        );
    }
    assert_eq!(
        entities_of("See docs/README.MD").paths,
        set(&["docs/README.md"])
    );
    assert_eq!(entities_of("Edit Cargo.toml").paths, set(&["Cargo.toml"]));
    assert!(
        entities_of("See https://example.com/a/b.html")
            .paths
            .is_empty()
    );
}

#[test]
fn dedup_config_keys_are_extracted() {
    let entities = entities_of(
        "The agent_defaults.build_tools list in the [feedback] section ignores the setting max_items.",
    );
    assert_eq!(
        entities.config_keys,
        set(&["agent_defaults.build_tools", "feedback", "max_items"])
    );
}

#[test]
fn dedup_error_codes_are_extracted() {
    let entities = entities_of(
        "rustc said E0277, the server answered status 404, the provider said invalid_request, and open gave ENOENT. It took 404 ms.",
    );
    assert_eq!(
        entities.error_codes,
        set(&["E0277", "ENOENT", "http_404", "invalid_request"])
    );
}

#[test]
fn dedup_templates_ignore_numbers_ids_paths_and_quotes() {
    let a = text_features(
        "Evidence: error: tool shell.run timed out after 30000 ms in /home/a/bcode/packages/x/src/lib.rs (request 3f2a9c1b7e, session 123e4567-e89b-12d3-a456-426614174000) at 2026-12-08T10:00:00Z for `cargo test`",
        None,
    );
    let b = text_features(
        "Evidence: error: tool shell.run timed out after 120 ms in /Users/b/packages/y/src/main.rs (request 0badc0ffee, session 00000000-1111-2222-3333-444444444444) at 2025-01-01T00:00:00Z for `cargo build`",
        None,
    );
    assert_eq!(a.templates.len(), 1);
    assert_eq!(a.templates, b.templates);
    let template = a.templates.first().expect("template");
    assert!(template.contains("<n>"), "{template}");
    assert!(template.contains("<path>"), "{template}");
    assert!(template.contains("<id>"), "{template}");
    assert!(template.contains("<str>"), "{template}");
    assert!(template.contains("<ts>"), "{template}");
    assert!(!template.contains("  "));
}

#[test]
fn dedup_templates_come_only_from_error_text() {
    let features = text_features(
        "The page looked fine.\nI moved on to the next task.\nthread 'main' panicked at src/lib.rs:4:5: index out of bounds",
        None,
    );
    assert_eq!(features.templates.len(), 1, "{:?}", features.templates);
    assert!(
        text_features("Everything worked.", None)
            .templates
            .is_empty()
    );
    assert!(text_features("It failed.", None).templates.is_empty());
}

#[test]
fn dedup_tokens_are_normalized_for_similarity() {
    let features = text_features(
        "The Tools were Failing when shell.run called page_create; it failed twice. A b",
        None,
    );
    assert_eq!(
        features.tokens,
        [
            "tool",
            "fail",
            "shell.run",
            "call",
            "page_create",
            "fail",
            "twice"
        ]
    );
}

#[test]
fn dedup_tokens_are_bounded() {
    let long = "alpha beta ".repeat(MAX_CANDIDATE_TEXT_BYTES);
    let features = text_features(&long, None);
    assert!(features.tokens.len() <= MAX_CANDIDATE_TEXT_BYTES / 2);
}

#[test]
fn dedup_areas_are_normalized() {
    assert_eq!(normalize_area(" Tools "), "tool");
    assert_eq!(normalize_area("tool"), "tool");
    assert_eq!(normalize_area("Permission Prompts"), "permission_prompt");
    let features = report_features(&with(plain(), None, Some("TOOLS")), None);
    assert_eq!(features.area.as_deref(), Some("tool"));
}

#[test]
fn dedup_item_features_match_the_report_they_were_filed_from() {
    let report = with(
        report(
            "shell.run times out",
            "Running cargo test via shell.run stops early.",
        ),
        Some("Error: command timed out after 120 seconds"),
        None,
    );
    let from_report = report_features(&report, None);
    let from_item = item_features(
        "bcode",
        &report.item_text(),
        Some(&report.title),
        None,
        None,
    );
    assert_eq!(from_report, from_item);
}

#[test]
fn dedup_entity_signatures_are_sorted_and_stable() {
    let a = text_features(
        "`shell.run` then `page_create` failed in packages/x/src/lib.rs with E0277",
        None,
    );
    let b = text_features(
        "E0277 in packages/x/src/lib.rs after `page_create` and `shell.run` failed",
        None,
    );
    assert_eq!(a.entities, b.entities);
    let signature = a.entity_signature();
    assert!(
        signature
            .starts_with("tools=page_create,shell.run|paths=packages/x/src/lib.rs|codes=E0277"),
        "{signature}"
    );
    assert_eq!(signature, a.entity_signature());
}

#[test]
fn dedup_long_entity_signatures_are_hashed() {
    let mut features = Features::default();
    features.entities.tools = (0..60)
        .map(|index| format!("tool_number_{index}"))
        .collect();
    let signature = features.entity_signature();
    assert!(signature.len() <= MAX_ENTITY_SIGNATURE_BYTES);
    assert!(signature.starts_with("fnv1a64:"));
    assert_eq!(signature, features.clone().entity_signature());
    features.entities.tools.insert("one_more_create".into());
    assert_ne!(signature, features.entity_signature());
}

// Scoring signals.

#[test]
fn dedup_equal_vague_fingerprints_add_evidence_but_do_not_attach() {
    let text = "The page_list output is ordered strangely.";
    let report = text_features(text, Some("confusing_output:page_list"));
    let without = score_of(&report, &text_features(text, None));
    let scored = score_of(
        &report,
        &text_features(text, Some("confusing_output:page_list")),
    );
    assert!(has_signal(
        &scored,
        "fingerprint=confusing_output:page_list"
    ));
    assert!(scored.score_permille > without.score_permille);
    assert_eq!(scored.matcher, Matcher::Similarity);
    assert!(!matches!(
        decide_default(&report, &[candidate(1, report.clone())]),
        Outcome::Attach(Scored {
            matcher: Matcher::Fingerprint,
            ..
        })
    ));
}

#[test]
fn dedup_same_kind_is_a_weak_positive() {
    let report = text_features(
        "Output from the tool is confusing.",
        Some("confusing_output:page_list"),
    );
    let same_kind = score_of(
        &report,
        &text_features(
            "Output from the tool is confusing.",
            Some("confusing_output:page_search"),
        ),
    );
    let none = score_of(
        &report,
        &text_features("Output from the tool is confusing.", None),
    );
    assert!(has_signal(&same_kind, "kind=confusing_output"));
    assert!(same_kind.score_permille > none.score_permille);
}

#[test]
fn dedup_entity_overlap_is_positive() {
    let report = text_features("`page_create` returned an empty body.", None);
    let shared = score_of(
        &report,
        &text_features("Calling `page_create` gave nothing back.", None),
    );
    let unrelated = score_of(&report, &text_features("Calling gave nothing back.", None));
    assert!(has_signal(&shared, "entities.tools=page_create"));
    assert!(shared.score_permille > unrelated.score_permille);
}

#[test]
fn dedup_shared_templates_are_positive() {
    let report = text_features("Evidence: error: request 42 failed with code 7", None);
    let shared = score_of(
        &report,
        &text_features("Logs: error: request 99 failed with code 3", None),
    );
    assert!(has_signal(&shared, "template=error: request <n> failed"));
}

#[test]
fn dedup_text_similarity_and_area_are_positive() {
    let ours = with(
        report(
            "Transcript jumps on resize",
            "Resizing the terminal makes the transcript jump.",
        ),
        None,
        Some("tui"),
    );
    let theirs = with(
        report(
            "Transcript jumps when resizing",
            "The transcript jumps when the terminal is resized.",
        ),
        None,
        Some("TUI"),
    );
    let mut item = item_features("bcode", &theirs.item_text(), None, None, None);
    item.area = theirs.area.as_deref().map(normalize_area);
    let scored = score_of(&report_features(&ours, None), &item);
    assert!(has_signal(&scored, "text=0."));
    assert!(has_signal(&scored, "area"));
    assert!(scored.score_permille > 0);
}

#[test]
fn dedup_disjoint_tools_are_a_strong_negative() {
    let report = text_features("`page_create` was not offered and publishing failed.", None);
    let other = score_of(
        &report,
        &text_features("`page_update` was not offered and publishing failed.", None),
    );
    assert!(has_signal(&other, "-tools_disjoint"));
    let same = score_of(
        &report,
        &text_features("`page_create` was not offered and publishing failed.", None),
    );
    assert!(same.score_permille >= other.score_permille + 500);
}

#[test]
fn dedup_disjoint_paths_are_negative() {
    let report = text_features("Confusing diff for packages/a/src/lib.rs", None);
    let scored = score_of(
        &report,
        &text_features("Confusing diff for packages/b/src/lib.rs", None),
    );
    assert!(has_signal(&scored, "-paths_disjoint"));
}

#[test]
fn dedup_different_kinds_are_negative() {
    let report = text_features("`page_create` problem", Some("schema_rejected:page_create"));
    let scored = score_of(
        &report,
        &text_features(
            "`page_create` problem",
            Some("tool_unavailable:page_create"),
        ),
    );
    assert!(has_signal(&scored, "-kind_mismatch"));
}

#[test]
fn dedup_long_closed_candidates_are_penalized() {
    let report = text_features("`page_create` timed out", None);
    let mut stale = candidate(1, report.clone());
    stale.status = FeedbackStatus::Verified;
    stale.last_active_ms = NOW_MS - 120 * DAY_MS;
    let mut recent = stale.clone();
    recent.last_active_ms = NOW_MS - 10 * DAY_MS;
    let stale_scored = scored_one(&report, &[stale], &observing());
    let recent_scored = scored_one(&report, &[recent], &observing());
    assert!(has_signal(&stale_scored, "-stale_closed"));
    assert!(!has_signal(&recent_scored, "-stale_closed"));
    assert!(stale_scored.score_permille < recent_scored.score_permille);
}

// Outcomes.

#[test]
fn dedup_equal_exact_fingerprints_attach() {
    let report = text_features("Anything", Some("tool_unavailable:page_create"));
    let other = text_features("Different words", Some("tool_unavailable:page_create"));
    let Outcome::Attach(scored) = decide_default(&report, &[candidate(7, other)]) else {
        panic!("expected attach");
    };
    assert_eq!(scored.id, FeedbackId(7));
    assert_eq!(scored.score_permille, 1000);
    assert_eq!(scored.matcher, Matcher::Fingerprint);
}

#[test]
fn dedup_exact_matches_prefer_open_then_resolved_then_recent_then_lower_id() {
    let report = text_features("x", Some("tool_unavailable:page_create"));
    let make = |id: u64, status: FeedbackStatus, last_active_ms: u64| Candidate {
        status,
        last_active_ms,
        ..candidate(id, report.clone())
    };
    let pick = |candidates: &[Candidate]| match decide_default(&report, candidates) {
        Outcome::Attach(scored) => scored.id.0,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        pick(&[
            make(1, FeedbackStatus::Verified, NOW_MS),
            make(2, FeedbackStatus::AgentResolved, NOW_MS),
            make(3, FeedbackStatus::Open, 1),
        ]),
        3
    );
    assert_eq!(
        pick(&[
            make(1, FeedbackStatus::Verified, NOW_MS),
            make(2, FeedbackStatus::AgentResolved, 1),
        ]),
        2
    );
    assert_eq!(
        pick(&[
            make(1, FeedbackStatus::Open, 5),
            make(2, FeedbackStatus::Open, 9),
        ]),
        2
    );
    assert_eq!(
        pick(&[
            make(4, FeedbackStatus::Open, 5),
            make(2, FeedbackStatus::Open, 5),
        ]),
        2
    );
}

#[test]
fn dedup_aliases_attach_and_take_precedence_over_fingerprints() {
    let report = text_features("x", Some("tool_unavailable:page_create"));
    let by_fingerprint = candidate(1, report.clone());
    let by_alias = candidate(2, text_features("unrelated words", None));
    let learned = Learned {
        aliases: [FeedbackId(2)].into(),
        distinct: BTreeSet::new(),
    };
    let outcome = decide(
        &report,
        &[by_fingerprint, by_alias],
        &learned,
        &ReportPolicy::default(),
        NOW_MS,
    );
    let Outcome::Attach(scored) = outcome else {
        panic!("expected attach");
    };
    assert_eq!(scored.id, FeedbackId(2));
    assert_eq!(scored.matcher, Matcher::Alias);
    assert_eq!(scored.score_permille, 1000);
}

#[test]
fn dedup_supported_similarity_attaches() {
    let report = text_features(
        "shell.run times out on cargo test. The shell.run tool stops cargo test after two minutes.\nError: command timed out after 120 seconds",
        None,
    );
    let other = text_features(
        "cargo test killed by shell.run timeout. shell.run stops cargo test after two minutes.\nError: command timed out after 300 seconds",
        None,
    );
    let Outcome::Attach(scored) = decide_default(&report, &[candidate(1, other)]) else {
        panic!("expected attach");
    };
    assert_eq!(scored.matcher, Matcher::Similarity);
    assert!(scored.score_permille >= ReportPolicy::default().attach_threshold);
    assert!(has_signal(&scored, "entities.tools=shell.run"));
    assert!(has_signal(&scored, "template="));
}

#[test]
fn dedup_text_alone_never_attaches() {
    let text = "The transcript jumps to the top when the terminal is resized during a reply.";
    let report = text_features(text, None);
    let lenient = ReportPolicy {
        attach_threshold: 300,
        review_threshold: 100,
        ..ReportPolicy::default()
    };
    let outcome = decide(
        &report,
        &[candidate(1, report.clone())],
        &Learned::default(),
        &lenient,
        NOW_MS,
    );
    let Outcome::Review(list) = outcome else {
        panic!("expected review, got {outcome:?}");
    };
    assert_eq!(list[0].score_permille, 299);
    assert!(has_signal(&list[0], "cap=review"));
}

#[test]
fn dedup_unrelated_reports_are_new() {
    let report = text_features("`page_create` was not offered.", None);
    let other = text_features("Session list is slow with hundreds of sessions.", None);
    assert!(matches!(
        decide_default(&report, &[candidate(1, other)]),
        Outcome::New(Some(_))
    ));
    assert_eq!(decide_default(&report, &[]), Outcome::New(None));
}

#[test]
fn dedup_uncertain_reports_go_to_review_best_first_and_bounded() {
    let report = text_features(
        "The page_list output is ordered strangely and hard to read.",
        Some("confusing_output:page_list"),
    );
    let candidates: Vec<Candidate> = (1..=8)
        .map(|id| {
            candidate(
                id,
                text_features(
                    "Output is ordered strangely and hard to read.",
                    Some("confusing_output:page_list"),
                ),
            )
        })
        .collect();
    let Outcome::Review(list) = decide_default(&report, &candidates) else {
        panic!("expected review");
    };
    assert_eq!(list.len(), MAX_ADJUDICATION_CANDIDATES);
    let ids: Vec<u64> = list.iter().map(|scored| scored.id.0).collect();
    assert_eq!(ids, [1, 2, 3, 4, 5]);
    assert!(
        list.iter()
            .all(|scored| scored.score_permille >= ReportPolicy::default().review_threshold)
    );
}

// Exclusions.

#[test]
fn dedup_excluded_candidates_never_match() {
    let report = text_features("x", Some("tool_unavailable:page_create"));
    let matching = candidate(1, report.clone());
    for status in [
        FeedbackStatus::Merged,
        FeedbackStatus::Dismissed,
        FeedbackStatus::Unrecognized,
    ] {
        let excluded = Candidate {
            status,
            ..matching.clone()
        };
        assert_eq!(decide_default(&report, &[excluded]), Outcome::New(None));
    }
    let mut other_app = matching.clone();
    other_app.features.app = "bmux".into();
    assert_eq!(decide_default(&report, &[other_app]), Outcome::New(None));
    let learned = Learned {
        aliases: [FeedbackId(1)].into(),
        distinct: [FeedbackId(1)].into(),
    };
    assert_eq!(
        decide(
            &report,
            &[matching],
            &learned,
            &ReportPolicy::default(),
            NOW_MS
        ),
        Outcome::New(None)
    );
}

#[test]
fn dedup_only_the_first_candidates_are_read() {
    let report = text_features("x", Some("tool_unavailable:page_create"));
    let mut candidates: Vec<Candidate> = (1..=MAX_CANDIDATES as u64)
        .map(|id| candidate(id, text_features("unrelated", None)))
        .collect();
    candidates.push(candidate(9999, report.clone()));
    assert!(!matches!(
        decide_default(&report, &candidates),
        Outcome::Attach(_)
    ));
}

// Determinism and bounds.

#[test]
fn dedup_decisions_are_deterministic_and_order_independent() {
    let report = text_features(
        "page_list output is confusing; the page_list tool sorts oddly.",
        Some("confusing_output:page_list"),
    );
    let candidates: Vec<Candidate> = [
        "page_list output looks random.",
        "The page_list tool sorts pages oddly and is confusing.",
        "page_search output is confusing.",
        "Transcript jumps on resize.",
    ]
    .iter()
    .zip(1..)
    .map(|(text, id)| candidate(id, text_features(text, Some("confusing_output:page_list"))))
    .collect();
    let first = decide_default(&report, &candidates);
    assert_eq!(first, decide_default(&report, &candidates));
    let mut reversed = candidates;
    reversed.reverse();
    assert_eq!(first, decide_default(&report, &reversed));
}

#[test]
fn dedup_signals_fit_the_model_limits() {
    let policy = ReportPolicy::default();
    for pair in PAIRS {
        let (_, outcome) = calibration::verdict(pair, &policy);
        let lists: Vec<&Scored> = match &outcome {
            Outcome::Attach(scored) => vec![scored],
            Outcome::Review(list) => list.iter().collect(),
            Outcome::New(scored) => scored.iter().collect(),
        };
        for scored in lists {
            assert_eq!(validate_signals(&scored.signals), Ok(()), "{}", pair.name);
        }
    }
}

// Labelled fixtures.

#[test]
fn dedup_fixture_calibration_never_attaches_distinct_pairs() {
    assert!(PAIRS.len() >= 40);
    let split = calibration::run(&ReportPolicy::default());
    println!("{split}");
    assert!(split.false_attaches.is_empty(), "{split}");
    assert!(split.missed_exact.is_empty(), "{split}");
    assert_eq!(split, calibration::run(&ReportPolicy::default()));
}
