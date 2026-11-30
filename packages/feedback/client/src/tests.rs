use bcode_feedback_models::{Facet, FeedbackId, FeedbackItem, FeedbackStatus, TriageState};

fn item(facets: Vec<Facet>) -> FeedbackItem {
    FeedbackItem {
        id: FeedbackId(7),
        app: "bdata".into(),
        text: "copy failed".into(),
        facets,
        created_at_ms: 0,
        updated_at_ms: 0,
        triage_state: TriageState::Pending,
        triage: None,
        status: FeedbackStatus::Open,
        status_change: None,
        links: Vec::new(),
        attachments: Vec::new(),
        triage_dispatch: None,
        overrides: bcode_feedback_models::TriageOverrides::default(),
        answers: Vec::new(),
        history: Vec::new(),
    }
}

#[test]
fn intake_context_names_the_item_and_withholds_sensitive_facets() {
    let context = crate::intake_context(
        &item(vec![
            Facet::new("bdata.dialect", "postgres"),
            Facet {
                key: "bdata.connection".into(),
                value: "postgres://u:hunter2@db".into(),
                sensitive: true,
            },
        ]),
        None,
    )
    .unwrap();
    let text = context
        .blocks
        .iter()
        .map(|block| format!("{}:{}", block.label, block.text))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("fb-7"));
    assert!(text.contains("app:bdata"));
    assert!(text.contains("bdata.dialect=postgres"));
    assert!(!text.contains("hunter2"));
    assert!(
        context.request_only.is_empty(),
        "item context must stay durable for later turns"
    );
}

#[test]
fn intake_context_fits_turn_context_bounds_with_maximum_facets() {
    let facets = (0..bcode_feedback_models::MAX_FACETS)
        .map(|n| {
            Facet::new(
                format!("{n:0>64}"),
                "v".repeat(bcode_feedback_models::MAX_FACET_VALUE_BYTES),
            )
        })
        .collect();
    let instructions = "i".repeat(crate::MAX_APP_INSTRUCTIONS_BYTES);
    let context = crate::intake_context(&item(facets), Some(&instructions)).unwrap();
    assert!(
        context.validate().is_ok(),
        "maximum-size facets and instructions must not make the intake turn invalid"
    );
    assert!(
        context
            .blocks
            .iter()
            .any(|block| block.label == "app-instructions")
    );
    for invalid in [
        String::new(),
        "i".repeat(crate::MAX_APP_INSTRUCTIONS_BYTES + 1),
    ] {
        assert!(matches!(
            crate::intake_context(&item(Vec::new()), Some(&invalid)),
            Err(crate::FeedbackClientError::Invalid(_))
        ));
    }
}

#[test]
fn the_reply_is_the_last_output_position_of_this_turn_only() {
    use bcode_session_models::{
        SessionEvent, SessionEventKind, SessionId, TurnId, TurnOutputPosition,
    };
    let session_id = SessionId::new();
    let event = |sequence, turn: &str, position, order, text: &str| SessionEvent {
        schema_version: 1,
        sequence,
        timestamp_ms: 0,
        session_id,
        provenance: None,
        kind: SessionEventKind::PositionedAssistantResponseSegment {
            turn_id: turn.into(),
            output_position: TurnOutputPosition::new(position),
            segment_id: format!("s{sequence}"),
            segment_order: order,
            text: text.into(),
        },
    };
    let events = vec![
        event(1, "t1", 1, 0, "Let me search first."),
        event(5, "t1", 3, 1, "related to fb-1."),
        event(4, "t1", 3, 0, "Recorded fb-2, "),
        event(6, "t2", 9, 0, "another turn"),
    ];
    assert_eq!(
        crate::final_reply(&events, &TurnId("t1".into())).as_deref(),
        Some("Recorded fb-2, related to fb-1.")
    );
    assert_eq!(crate::final_reply(&events, &TurnId("t3".into())), None);
}

fn event(
    by: bcode_feedback_models::Actor,
    change: bcode_feedback_models::FeedbackChange,
) -> bcode_feedback_models::FeedbackEvent {
    bcode_feedback_models::FeedbackEvent {
        at_ms: 0,
        by,
        change,
    }
}

#[test]
fn a_first_triage_turn_is_the_feedback_itself() {
    assert_eq!(crate::turn_text(&item(Vec::new())), "copy failed");
}

#[test]
fn a_retriage_turn_lists_what_changed_since_triage_and_the_persons_fields() {
    use bcode_feedback_models::{Actor, FeedbackChange, TriageOverrides};
    let mut changed = item(Vec::new());
    changed.text = "copy fails on large tables".into();
    changed.overrides = TriageOverrides {
        title: Some("Large copies fail".into()),
        ..TriageOverrides::default()
    };
    changed.history = vec![
        event(
            Actor::User,
            FeedbackChange::Note {
                text: "before triage".into(),
            },
        ),
        event(
            Actor::Agent,
            FeedbackChange::Triaged {
                title: "Copy fails".into(),
            },
        ),
        event(
            Actor::User,
            FeedbackChange::Edited {
                previous: "copy failed".into(),
                text: "copy fails on large tables".into(),
            },
        ),
        event(
            Actor::User,
            FeedbackChange::Answered {
                question: "Which dialect?".into(),
                answer: "postgres".into(),
            },
        ),
        event(
            Actor::User,
            FeedbackChange::FacetSet {
                facet: Facet {
                    key: "bdata.connection".into(),
                    value: "hunter2".into(),
                    sensitive: true,
                },
            },
        ),
    ];
    let text = crate::turn_text(&changed.redacted());
    assert!(
        text.starts_with("fb-7 changed since you triaged it."),
        "{text}"
    );
    assert!(text.contains("The person edited the text. Previous wording: \"copy failed\""));
    assert!(text.contains("The person answered \"Which dialect?\": \"postgres\""));
    assert!(text.contains("Fields the person set, which keep their values: title"));
    assert!(text.ends_with("Current feedback:\ncopy fails on large tables"));
    // Changes before the last triage were already seen; sensitive values never reach the model.
    assert!(!text.contains("before triage"));
    assert!(!text.contains("hunter2"));
}

#[test]
fn a_retriage_turn_keeps_the_newest_changes_within_its_bound() {
    use bcode_feedback_models::{Actor, FeedbackChange};
    let mut changed = item(Vec::new());
    changed.history.push(event(
        Actor::Agent,
        FeedbackChange::Triaged {
            title: "Copy fails".into(),
        },
    ));
    for n in 0..100 {
        changed.history.push(event(
            Actor::User,
            FeedbackChange::Note {
                text: format!("note {n:03} {}", "x".repeat(4000)),
            },
        ));
    }
    let text = crate::turn_text(&changed);
    assert!(text.contains("earlier changes left out"));
    assert!(text.contains("note 099"));
    assert!(!text.contains("note 000"));
    assert!(text.len() < 32 * 1024);
}
