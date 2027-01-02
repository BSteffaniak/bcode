use bcode_feedback_models::{
    FeedbackId, FeedbackItem, FeedbackPage, ListOrder, ReportId, StoredReport, TriageDispatch,
    TriageDispatchState,
};
use clap::Parser as _;

use crate::render::{
    Cut, Inbox, inbox_json, inbox_text, page_text, report_line, report_text, triage_status,
};

use crate::{FeedbackCli, FeedbackCommand};

#[test]
fn submit_parses_facets_text_and_modes() {
    let cli = FeedbackCli::try_parse_from([
        "feedback",
        "submit",
        "--app",
        "bmux",
        "--facet",
        "bmux.pane=3",
        "--sensitive-facet",
        "token=abc=def",
        "--wait",
        "split",
        "flickers",
    ])
    .unwrap();
    let FeedbackCommand::Submit(args) = cli.command else {
        panic!("submit");
    };
    assert_eq!(args.app.as_deref(), Some("bmux"));
    assert_eq!(args.facets, vec![("bmux.pane".into(), "3".into())]);
    assert_eq!(
        args.sensitive_facets,
        vec![("token".into(), "abc=def".into())]
    );
    assert_eq!(args.wait, Some(600));
    assert_eq!(args.text.join(" "), "split flickers");

    assert!(
        FeedbackCli::try_parse_from(["feedback", "submit", "--no-triage", "--wait", "--app", "x"])
            .is_err(),
        "recording without triage cannot wait for a reply"
    );
    assert!(
        FeedbackCli::try_parse_from(["feedback", "submit", "--request-json", "--app", "x"])
            .is_err(),
        "a JSON request carries its own app"
    );
    assert!(FeedbackCli::try_parse_from(["feedback", "submit", "--request-json"]).is_ok());
}

#[test]
fn ids_parse_in_either_form() {
    let cli = FeedbackCli::try_parse_from(["feedback", "verify", "12", "--note", "works"]).unwrap();
    let FeedbackCommand::Verify(args) = cli.command else {
        panic!("verify");
    };
    assert_eq!(args.id, FeedbackId(12));
    assert!(FeedbackCli::try_parse_from(["feedback", "show", "fb-x"]).is_err());
}

#[test]
fn triage_takes_one_or_more_ids() {
    let cli = FeedbackCli::try_parse_from(["feedback", "triage", "fb-3", "4", "--json"]).unwrap();
    let FeedbackCommand::Triage { ids, json } = cli.command else {
        panic!("triage");
    };
    assert_eq!(ids, vec![FeedbackId(3), FeedbackId(4)]);
    assert!(json);
    assert!(
        FeedbackCli::try_parse_from(["feedback", "triage"]).is_err(),
        "an id is required"
    );
}

#[test]
fn editing_commands_parse_their_arguments() {
    let parse = |args: &[&str]| {
        FeedbackCli::try_parse_from(std::iter::once("feedback").chain(args.iter().copied()))
            .unwrap()
            .command
    };
    let FeedbackCommand::Edit(edit) = parse(&["edit", "fb-4", "--no-retriage", "new", "words"])
    else {
        panic!("edit");
    };
    assert_eq!((edit.id, edit.no_retriage), (FeedbackId(4), true));
    assert_eq!(edit.text.join(" "), "new words");
    assert!(
        FeedbackCli::try_parse_from(["feedback", "edit", "fb-4", "--retriage", "--no-retriage"])
            .is_err()
    );

    let FeedbackCommand::Answer(answer) = parse(&["answer", "fb-4", "-q", "2", "tab", "two"])
    else {
        panic!("answer");
    };
    assert_eq!(answer.question, Some(2));
    assert_eq!(answer.text.join(" "), "tab two");

    let FeedbackCommand::Set(set) = parse(&[
        "set",
        "fb-4",
        "--title",
        "Stuck readout",
        "--severity",
        "high",
        "--tag",
        "perf",
        "--tag",
        "+theme",
        "--tag",
        "-stale",
        "--facet",
        "bmux.pane=1",
        "--unset-facet",
        "bmux.tab",
        "--clear",
        "category",
    ]) else {
        panic!("set");
    };
    assert_eq!(set.title.as_deref(), Some("Stuck readout"));
    assert_eq!(set.tags, vec!["perf", "+theme", "-stale"]);
    assert_eq!(set.unset_facets, vec!["bmux.tab"]);
    assert_eq!(set.clear.len(), 1);

    let FeedbackCommand::Attach(attach) = parse(&[
        "attach",
        "fb-4",
        "a.png",
        "logs",
        "--description",
        "the readout",
    ]) else {
        panic!("attach");
    };
    assert_eq!(attach.paths.len(), 2);
    assert!(matches!(
        parse(&["detach", "fb-4", "screen-now.png"]),
        FeedbackCommand::Detach { attachment, .. } if attachment == "screen-now.png"
    ));
    assert!(matches!(
        parse(&["history", "fb-4", "--json"]),
        FeedbackCommand::History { json: true, .. }
    ));
    let FeedbackCommand::Submit(submit) =
        parse(&["submit", "--app", "bmux", "--attach", "a.png", "stuck"])
    else {
        panic!("submit");
    };
    assert_eq!(submit.attach.len(), 1);
}

#[test]
fn attachment_names_and_media_types_come_from_the_path() {
    use std::path::Path;
    assert_eq!(
        crate::editing::attachment_name(Path::new("/tmp/my screen (1).png")),
        "my_screen__1_.png"
    );
    assert_eq!(
        crate::editing::attachment_name(Path::new("/tmp/.hidden")),
        "hidden"
    );
    assert_eq!(
        crate::editing::attachment_name(Path::new("/")),
        "attachment"
    );
    assert_eq!(
        crate::editing::media_type(Path::new("/x/a.PNG")),
        "image/png"
    );
    assert_eq!(
        crate::editing::media_type(Path::new("/x/server.log")),
        "text/plain"
    );
    assert_eq!(
        crate::editing::media_type(Path::new("/x/unknown.bin")),
        "application/octet-stream"
    );
}

#[test]
fn history_timestamps_are_utc_calendar_times() {
    assert_eq!(crate::render::timestamp(0), "1970-01-01 00:00Z");
    // 2026-11-30 17:16:00 UTC.
    assert_eq!(
        crate::render::timestamp(1_796_058_960_000),
        "2026-11-30 17:16Z"
    );
    // A leap day.
    assert_eq!(
        crate::render::timestamp(1_709_164_800_000),
        "2024-02-29 00:00Z"
    );
}

#[test]
fn fix_and_investigate_take_items_a_repository_and_direction() {
    let cli = FeedbackCli::try_parse_from([
        "feedback",
        "fix",
        "fb-2",
        "3",
        "--repo",
        ".",
        "-m",
        "keep it small",
        "--headless",
        "--wait",
    ])
    .unwrap();
    assert!(cli.command.admits_turns());
    let FeedbackCommand::Fix(args) = cli.command else {
        panic!("fix");
    };
    assert_eq!(args.ids, vec![FeedbackId(2), FeedbackId(3)]);
    assert_eq!(args.repo.as_deref(), Some(std::path::Path::new(".")));
    assert_eq!(args.instructions.as_deref(), Some("keep it small"));
    assert!(args.headless);
    assert_eq!(args.wait, Some(1800));

    let cli =
        FeedbackCli::try_parse_from(["feedback", "investigate", "fb-2", "--print-prompt"]).unwrap();
    assert!(matches!(
        cli.command,
        FeedbackCommand::Investigate(ref args) if args.print_prompt && !args.headless
    ));
    assert!(
        !FeedbackCli::try_parse_from(["feedback", "show", "fb-2"])
            .unwrap()
            .command
            .admits_turns()
    );

    for invalid in [
        &["feedback", "fix"][..],
        &["feedback", "fix", "fb-2", "--wait"],
        &["feedback", "fix", "fb-2", "--print-prompt", "--headless"],
        &[
            "feedback", "fix", "1", "2", "3", "4", "5", "6", "7", "8", "9",
        ],
    ] {
        assert!(
            FeedbackCli::try_parse_from(invalid).is_err(),
            "{invalid:?} must be rejected"
        );
    }
}

#[test]
fn next_steps_follow_the_items_status() {
    use bcode_feedback_models::{FeedbackStatus, Triage};
    let mut item = bcode_feedback_models::FeedbackItem {
        id: FeedbackId(2),
        app: "bcode".into(),
        text: "slow".into(),
        facets: Vec::new(),
        created_at_ms: 0,
        updated_at_ms: 0,
        triage_state: bcode_feedback_models::TriageState::Triaged,
        triage: None,
        status: FeedbackStatus::Open,
        status_change: None,
        links: Vec::new(),
        attachments: Vec::new(),
        triage_dispatch: None,
        overrides: bcode_feedback_models::TriageOverrides::default(),
        answers: Vec::new(),
        history: Vec::new(),
        reporter: None,
        fingerprint: None,
        occurrence_summary: None,
        merged_into: None,
        suspected_regression: false,
        occurrences: Vec::new(),
    };
    let next = |item: &bcode_feedback_models::FeedbackItem| crate::render::next_step(item);
    assert!(next(&item).unwrap().contains("`feedback fix fb-2`"));
    item.triage = Some(Triage {
        title: "Slow".into(),
        open_questions: vec!["Where?".into()],
        ..Triage::default()
    });
    assert!(next(&item).unwrap().contains("feedback answer fb-2"));
    item.status = FeedbackStatus::AgentResolved;
    assert!(next(&item).unwrap().contains("feedback verify fb-2"));
    item.status = FeedbackStatus::Verified;
    assert_eq!(next(&item), None);
}

#[test]
fn an_unconfigured_repository_explains_both_ways_to_choose_one() {
    let message = crate::work::unconfigured_message(
        &[],
        &["bmux"],
        bcode_feedback_client::WorkMode::Investigate,
    );
    assert!(message.contains("no repository is configured for bmux"));
    assert!(message.contains("feedback investigate"));
    assert!(message.contains("--repo <path>"));
    assert!(message.contains("[plugins.config.\"bcode.feedback\".repos]"));
    assert!(message.contains("bmux = \"/path/to/bmux\""));
}

#[test]
fn configured_repositories_expand_the_home_directory() {
    let home = std::env::var_os("HOME").expect("HOME");
    assert_eq!(
        crate::work::expand_home("~/src/bmux"),
        std::path::Path::new(&home).join("src/bmux")
    );
    assert_eq!(
        crate::work::expand_home("/src/bmux"),
        std::path::PathBuf::from("/src/bmux")
    );
}

#[test]
fn outside_agents_resolve_and_note_through_the_command_line() {
    let cli = FeedbackCli::try_parse_from([
        "feedback",
        "resolve",
        "fb-8",
        "--note",
        "fixed",
        "--commit",
        "abc",
        "--commit",
        "def",
        "--session",
        "run-1",
    ])
    .unwrap();
    let FeedbackCommand::Resolve(args) = cli.command else {
        panic!("resolve");
    };
    assert_eq!(args.id, FeedbackId(8));
    assert_eq!(args.commits, vec!["abc", "def"]);
    assert_eq!(args.session.as_deref(), Some("run-1"));
    assert!(
        FeedbackCli::try_parse_from(["feedback", "resolve", "fb-8"]).is_err(),
        "a resolution needs a note"
    );
    let cli =
        FeedbackCli::try_parse_from(["feedback", "note", "--as-agent", "fb-8", "found", "it"])
            .unwrap();
    assert!(matches!(cli.command, FeedbackCommand::Note(ref args) if args.as_agent));
    let cli = FeedbackCli::try_parse_from(["feedback", "fix", "fb-8", "--no-worktree"]).unwrap();
    assert!(matches!(cli.command, FeedbackCommand::Fix(ref args) if args.no_worktree));
}

#[test]
fn only_commands_that_may_start_model_work_need_provider_authentication() {
    let parse = |args: &[&str]| {
        FeedbackCli::try_parse_from(std::iter::once("feedback").chain(args.iter().copied()))
            .unwrap()
            .command
    };
    for model_work in [
        &["submit", "--app", "bmux", "flickers"][..],
        &["triage", "fb-3"],
        &["session"],
        &["fix", "fb-3", "--repo", "/tmp"],
        &["investigate", "fb-3", "--repo", "/tmp"],
    ] {
        assert!(parse(model_work).submits_model_work(), "{model_work:?}");
    }
    for store_only in [
        &["submit", "--app", "bmux", "--no-triage", "flickers"][..],
        &["list"],
        &["show", "fb-3"],
        &["history", "fb-3"],
        &["inbox"],
        &["reports"],
        &["stats"],
        &["note", "fb-3", "seen again"],
        &["verify", "fb-3"],
        &["dismiss", "fb-3"],
        &["reopen", "fb-3"],
        &["set", "fb-3", "--title", "flicker"],
        &["answer", "fb-3", "--question", "1", "yes"],
        &["merge", "fb-3", "fb-4", "--reason", "same"],
        &["unmerge", "fb-4"],
        &["resolve", "fb-3", "--note", "fixed"],
        &["detach-occurrence", "fb-3", "1"],
        &["clear-regression", "fb-3"],
        &["link", "fb-3", "fb-4"],
        &["transcript", "fb-3", "1"],
        &["sync"],
        &["export-reports"],
    ] {
        assert!(!parse(store_only).submits_model_work(), "{store_only:?}");
    }
}

#[test]
fn transcript_sync_and_export_commands_parse() {
    let cli =
        FeedbackCli::try_parse_from(["feedback", "transcript", "fb-9", "3", "--json"]).unwrap();
    assert!(matches!(
        cli.command,
        FeedbackCommand::Transcript {
            id: FeedbackId(9),
            occurrence: 3,
            json: true,
        }
    ));

    let cli = FeedbackCli::try_parse_from(["feedback", "sync", "--json"]).unwrap();
    assert!(matches!(cli.command, FeedbackCommand::Sync { json: true }));

    let cli = FeedbackCli::try_parse_from([
        "feedback",
        "export-reports",
        "--limit",
        "50",
        "--after-report-id",
        "r-12",
        "--after-outbox-id",
        "7",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        FeedbackCommand::ExportReports {
            limit: 50,
            after_report_id: Some(ReportId(12)),
            after_outbox_id: Some(7),
            json: false
        }
    ));
}

#[test]
fn occurrence_line_shows_machine_repository_version_and_transcript_hint() {
    use bcode_feedback_models::{Matcher, Occurrence, Reporter, ReporterKind};
    let occurrence = Occurrence {
        id: 2,
        report: Some(ReportId(11)),
        reporter: Reporter {
            kind: ReporterKind::Agent,
            machine: Some("boat-alpha".into()),
            collected_by: None,
            session_id: Some("sess-42".into()),
            repository: Some("BSteffaniak/bcode".into()),
            app_version: Some("0.1.0".into()),
            profile: None,
            model: None,
        },
        app: "bcode".into(),
        at_ms: 1_700_000_000_000,
        last_at_ms: 1_700_000_000_000,
        repeat_count: 1,
        context: "failed to apply patch".into(),
        evidence: None,
        matcher: Matcher::Fingerprint,
        score_permille: 1000,
        signals: Vec::new(),
        moved_from: None,
        has_transcript: true,
        transcript_bytes: Some(2048),
        transcript_truncated: true,
    };
    let line = crate::render::occurrence_line(FeedbackId(7), &occurrence);
    assert!(line.contains("machine boat-alpha"), "{line}");
    assert!(line.contains("session sess-42"), "{line}");
    assert!(line.contains("repo BSteffaniak/bcode"), "{line}");
    assert!(line.contains("bcode 0.1.0"), "{line}");
    assert!(
        line.contains("feedback transcript fb-7 2") && line.contains("truncated"),
        "{line}"
    );
}

fn item(id: u64) -> FeedbackItem {
    bcode_feedback_models::FeedbackItem {
        id: FeedbackId(id),
        app: "bcode".into(),
        text: "page_create was not offered".into(),
        facets: Vec::new(),
        created_at_ms: 0,
        updated_at_ms: 0,
        triage_state: bcode_feedback_models::TriageState::Pending,
        triage: None,
        status: bcode_feedback_models::FeedbackStatus::Open,
        status_change: None,
        links: Vec::new(),
        attachments: Vec::new(),
        triage_dispatch: None,
        overrides: bcode_feedback_models::TriageOverrides::default(),
        answers: Vec::new(),
        history: Vec::new(),
        reporter: None,
        fingerprint: None,
        occurrence_summary: None,
        merged_into: None,
        suspected_regression: false,
        occurrences: Vec::new(),
    }
}

#[test]
fn items_filed_from_reports_say_triage_was_not_requested() {
    use bcode_feedback_models::{Reporter, ReporterKind};
    let mut item = item(7);
    item.reporter = Some(Reporter::new(ReporterKind::Agent));
    let status = crate::render::triage_status(&item);
    assert!(status.starts_with("not requested"), "{status}");
    assert!(status.contains("agent report"), "{status}");
    item.reporter = None;
    assert_eq!(crate::render::triage_status(&item), "not requested");
}

fn dispatch(state: TriageDispatchState) -> TriageDispatch {
    TriageDispatch {
        state,
        generation: 1,
        attempts: 1,
        requested_at_ms: 0,
        updated_at_ms: 0,
        next_attempt_at_ms: None,
        last_error: Some("the intake session is gone".into()),
        blocked_reason: (state == TriageDispatchState::Blocked)
            .then(|| "the model refused".to_owned()),
        session_id: None,
        turn_id: None,
    }
}

#[test]
fn a_list_in_any_order_says_how_it_continues() {
    let page = |next_before, next_offset| FeedbackPage {
        items: vec![item(7)],
        next_before,
        next_offset,
    };
    let text = page_text(&page(None, Some(25)), ListOrder::Occurrences);
    assert!(
        text.ends_with("More: --sort occurrences --offset 25\n"),
        "{text}"
    );
    let text = page_text(&page(None, Some(50)), ListOrder::LastSeen);
    assert!(
        text.ends_with("More: --sort last-seen --offset 50\n"),
        "{text}"
    );
    let text = page_text(&page(Some(FeedbackId(7)), None), ListOrder::Newest);
    assert!(text.ends_with("More: --before fb-7\n"), "{text}");
    assert!(!page_text(&page(None, None), ListOrder::LastSeen).contains("More"));
    // The hint is accepted as it is printed.
    let cli =
        FeedbackCli::try_parse_from(["feedback", "list", "--sort", "last-seen", "--offset", "50"])
            .unwrap();
    assert!(matches!(cli.command, FeedbackCommand::List(args) if args.offset == Some(50)));
}

#[test]
fn the_inbox_says_what_it_did_not_look_at() {
    let cut = [Cut {
        items: "open untriaged",
        filter: "--status open --pending",
        before: FeedbackId(12),
    }];
    let problems = ["max_new_per_day has the invalid value 1.5".to_owned()];
    let inbox = Inbox {
        resolved: &[],
        questions: &[],
        stalled: &[],
        ready: &[],
        cut: &cut,
        policy_problems: &problems,
    };
    let text = inbox_text(&inbox);
    assert!(
        text.contains("`feedback list --status open --pending --before fb-12`"),
        "{text}"
    );
    assert!(text.contains(&problems[0]), "{text}");
    assert!(!text.contains("Nothing waiting"), "{text}");
    let json = inbox_json(&inbox);
    assert_eq!(json["not_shown"][0]["items"], "open untriaged");
    assert_eq!(json["policy_problems"][0], problems[0].as_str());

    let empty = Inbox {
        cut: &[],
        policy_problems: &[],
        ..inbox
    };
    assert_eq!(inbox_text(&empty), "Nothing waiting on you.\n");
}

#[test]
fn failures_show_their_reason_in_lists_and_details() {
    let mut item = item(7);
    item.triage_dispatch = Some(dispatch(TriageDispatchState::Blocked));
    let page = |item: &FeedbackItem| {
        let page = FeedbackPage {
            items: vec![item.clone()],
            next_before: None,
            next_offset: None,
        };
        page_text(&page, ListOrder::Newest)
    };
    assert!(page(&item).contains("the model refused"));
    assert!(triage_status(&item).contains("the model refused"));
    item.triage_dispatch = Some(dispatch(TriageDispatchState::Queued));
    assert!(page(&item).contains("the intake session is gone"));
    assert!(triage_status(&item).contains("the intake session is gone"));
    item.merged_into = Some(FeedbackId(3));
    assert!(triage_status(&item).starts_with("paused: merged into fb-3"));

    let mut report: StoredReport = serde_json::from_value(serde_json::json!({
        "id": 17,
        "report": {"app": "bcode", "title": "page_list is odd", "what_happened": "It is."},
        "reporter": {"kind": "agent"},
        "at_ms": 1,
        "state": "pending",
    }))
    .unwrap();
    assert!(!report_line(&report).contains("not decided"));
    report.last_error = Some(format!("the provider\nrefused {}", "x".repeat(500)));
    let line = report_line(&report);
    assert!(
        line.contains("not decided: the provider refused xxx"),
        "{line}"
    );
    assert!(line.lines().count() == 2 && line.len() < 400, "{line}");
    let detail = report_text(&report);
    assert!(detail.contains(&"x".repeat(500)), "{detail}");
    assert!(detail.contains("It is."), "{detail}");
}

#[test]
fn one_report_is_shown_by_its_id() {
    let cli = FeedbackCli::try_parse_from(["feedback", "reports", "r-17"]).unwrap();
    assert!(matches!(
        cli.command,
        FeedbackCommand::Reports {
            id: Some(ReportId(17)),
            ..
        }
    ));
    assert!(
        FeedbackCli::try_parse_from(["feedback", "reports", "r-17", "--state", "held"]).is_err()
    );
}
