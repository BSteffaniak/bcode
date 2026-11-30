use bcode_feedback_models::FeedbackId;
use clap::Parser as _;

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
