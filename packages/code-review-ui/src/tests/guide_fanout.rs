//! A guide written by child agents: the fan-out started from the guide panel, children created
//! under the assistant's conversation with its model and effort and bound to their own area,
//! at most `max_parallel` at once, synthesis asked of the conversation once every area is
//! written (reusing the areas' citation ids), stopping every child, resuming after the app is
//! closed and opened again, the cost confirmation, and the verifier's checks.
//!
//! Children and the conversation are scripted the way the fake provider replays a turn: each
//! write runs through the review tools against the store the app reads, and the session's
//! transcript is delivered to the app as running, then finished.

use super::assistant::{Setup, answer, setup_with, snapshot, user};
use crate::testing::backend::TestBackend;
use bcode_code_review::assistant::guide::GuideWriteOutcome;
use bcode_code_review::assistant::{ReviewRef, ReviewTools};
use bcode_code_review::document::ItemKey;
use bcode_code_review::guide::config::{GuideConfig, VerifyMode};
use bcode_code_review::guide::write::GuideOp;
use bcode_code_review_models::{
    GenerationState, GetGuideVersionRequest, GrantMode, GuideAreaStatus, GuideStatus,
    ListGuideAreasRequest, ReviewLineSide,
};
use bcode_session_view_models::SessionViewSnapshot;

const PARENT_MODEL: &str = "sonnet-test";
const PARENT_EFFORT: &str = "high";

fn backend(config: GuideConfig) -> TestBackend {
    TestBackend::default().with_guide_config(config)
}

/// A fan-out of one child at a time, never asking to confirm, without a verifier.
fn serial() -> GuideConfig {
    GuideConfig {
        max_parallel: Some(1),
        confirm_above_tokens: u64::MAX,
        verify: VerifyMode::Never,
        ..GuideConfig::default()
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

/// The assistant's conversation, running `PARENT_MODEL` at `PARENT_EFFORT`.
fn conversation(setup: &mut Setup) -> String {
    setup
        .backend
        .host()
        .set_model_catalog(Ok(crate::host::ModelCatalog::default()));
    setup.scenario.key("ctrl+k");
    setup.settle();
    let session = setup.send("Hello");
    let host = setup.backend.host();
    let runtime = runtime();
    runtime
        .block_on(crate::host::ReviewHost::set_session_model(
            host.as_ref(),
            session.clone(),
            Some("bcode.fake-provider".into()),
            PARENT_MODEL.to_owned(),
            Some("review-work".into()),
        ))
        .expect("model");
    runtime
        .block_on(crate::host::ReviewHost::set_session_reasoning(
            host.as_ref(),
            session.clone(),
            Some(PARENT_EFFORT.to_owned()),
        ))
        .expect("effort");
    // The conversation's turn ends, so the review has the keyboard back.
    setup.deliver(&session, snapshot(vec![user("Hello"), answer("Hi.")]));
    session
}

/// Open the guide panel and press `f`.
fn fan_out(setup: &mut Setup) {
    setup.scenario.key("esc");
    setup.settle();
    setup.scenario.key("alt+g");
    setup.settle();
    setup.scenario.key("f");
    setup.settle();
}

fn settle_until(setup: &mut Setup, what: &str, done: impl Fn(&Setup) -> bool) {
    for _ in 0..20 {
        if done(setup) {
            return;
        }
        setup.settle();
    }
    let screen = setup.settle();
    assert!(done(setup), "{what}:\n{}", screen.text());
}

/// The guide on screen's id, version and fan-out progress.
fn progress(setup: &Setup) -> Option<(String, u32, GenerationState)> {
    let guide = setup.app().review()?.guide()?;
    Some((
        guide.guide.guide_id.clone(),
        guide.version.version,
        guide.version.generation.clone()?,
    ))
}

/// The stored fan-out progress of `guide_id`'s current version.
fn stored(setup: &Setup, guide_id: &str) -> (GuideStatus, GenerationState) {
    let record = setup
        .backend
        .call_now(GetGuideVersionRequest {
            repo_path: std::path::PathBuf::from(&setup.review.repo_root),
            guide_id: guide_id.to_owned(),
            version: None,
        })
        .version
        .expect("version");
    (
        record.version.status,
        record.version.generation.expect("fan-out progress"),
    )
}

/// A new-side line the review shows: its path and number.
fn cited_line(setup: &Setup) -> (String, u32) {
    let review = setup.app().review().expect("review");
    let doc = review.document().expect("document");
    (0..doc.len())
        .filter_map(|index| doc.item(index))
        .find_map(|item| match item.key() {
            ItemKey::Line {
                file,
                line,
                side: ReviewLineSide::New,
            } => Some((file.path.clone(), line)),
            ItemKey::LinePair {
                file,
                new: Some(new),
                ..
            } => Some((file.path.clone(), new)),
            _ => None,
        })
        .expect("a new-side line")
}

/// Run `ops` as `session` through the review tools.
fn write_as(setup: &Setup, session: &str, guide_id: &str, ops: &serde_json::Value) -> bool {
    let services = setup.backend.services();
    let data = bcode_code_review::ReviewData::default();
    let mut tools = ReviewTools::new(&data, services.store());
    let opened = tools
        .open(
            std::path::Path::new(&setup.review.repo_root),
            &ReviewRef::Session(session.to_owned()),
        )
        .expect("bound review");
    let ops: Vec<GuideOp> = serde_json::from_value(ops.clone()).expect("ops");
    matches!(
        tools
            .guide_write(
                &opened,
                Some(session),
                guide_id,
                None,
                None,
                ops,
                &GuideConfig::default(),
            )
            .expect("write ran"),
        GuideWriteOutcome::Written(_)
    )
}

/// `session`'s turn: running, then finished.
fn run_turn(setup: &mut Setup, session: &str, text: &str) {
    let mut running: SessionViewSnapshot = snapshot(vec![user(text)]);
    running.runtime.active_turn_id = Some("turn-1".to_owned());
    setup.deliver(session, running);
    setup.deliver(session, snapshot(vec![user(text), answer("Done.")]));
}

/// Only what the reviewer typed went to the conversation `parent` as a person's message.
fn assert_only_the_greeting_is_the_reviewers(setup: &Setup, parent: &str) {
    for (session, request) in setup.backend.host().turns() {
        if session == parent {
            assert_eq!(
                request.correlation_id.is_none(),
                request.text == "Hello",
                "{request:?}"
            );
        }
    }
}

/// The synthesis message sent to the conversation `parent`.
fn synthesis_text(setup: &Setup, parent: &str) -> String {
    setup
        .backend
        .host()
        .turns()
        .into_iter()
        .rev()
        .find(|(session, request)| session == parent && request.text.contains("Synthesize"))
        .map(|(_, request)| request.text)
        .expect("synthesis was asked")
}

/// The running child writes its area (one cited step) and its turn ends.
fn child_writes_its_area(setup: &mut Setup, guide_id: &str, child: &str, area_id: &str) {
    let (path, line) = cited_line(setup);
    assert!(write_as(
        setup,
        child,
        guide_id,
        &serde_json::json!([{"op": "area_result", "area_id": area_id, "sections": [
            {"id": "a1", "kind": "step", "title": format!("Area {area_id}"), "body": "Changes here [[1]].",
             "citations": [{"path": path, "side": "new", "start_line": line, "end_line": line}]}
        ]}]),
    ));
    run_turn(setup, child, "write your area");
}

/// The child session writing `area_id`, once it runs.
fn child_of(setup: &Setup, area_id: &str) -> Option<String> {
    let (guide_id, _, _) = progress(setup)?;
    let (_, generation) = stored(setup, &guide_id);
    let area = generation.area(area_id)?;
    (area.status == GuideAreaStatus::Running)
        .then(|| area.session_id.clone())
        .flatten()
}

#[test]
#[allow(clippy::too_many_lines)]
fn children_write_only_their_areas_one_at_a_time_and_the_conversation_synthesizes_them() {
    let mut setup = setup_with(backend(serial()), 170, 50, true);
    let parent = conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "the fan-out starts", |setup| {
        progress(setup).is_some() && !setup.backend.host().child_sessions().is_empty()
    });
    let (guide_id, version, generation) = progress(&setup).expect("progress");
    let areas: Vec<String> = generation
        .areas
        .iter()
        .map(|area| area.area_id.clone())
        .collect();
    assert_ne!(areas.len(), 0);
    let host = setup.backend.host();
    assert_eq!(
        host.child_sessions().len(),
        1,
        "max_parallel 1: one child runs, the rest wait"
    );
    let screen = setup.settle();
    assert!(
        screen.contains(&format!("areas 0/{}", areas.len())),
        "the panel shows the fan-out: {}",
        screen.text()
    );

    for (index, area_id) in areas.iter().enumerate() {
        settle_until(&mut setup, "the area's child runs", |setup| {
            child_of(setup, area_id).is_some()
        });
        let child = child_of(&setup, area_id).expect("child");
        let children = host.child_sessions();
        assert_eq!(children.len(), index + 1, "{children:?}");
        assert_eq!(
            children[index],
            (parent.clone(), child.clone()),
            "a child of the conversation"
        );
        let (_, request) = host
            .turns()
            .into_iter()
            .find(|(session, _)| *session == child)
            .expect("the child's turn");
        assert_eq!(
            request.agent.as_deref(),
            Some(crate::assistant::profile::GUIDE_WRITER_PROFILE_ID)
        );
        assert_eq!(request.correlation_id.as_ref(), Some(&child));
        assert!(request.text.contains(area_id.as_str()), "{}", request.text);
        assert!(
            host.model_log()
                .contains(&format!("submit {child} {PARENT_MODEL} {PARENT_EFFORT}")),
            "the child runs the conversation's model and effort: {:?}",
            host.model_log()
        );
        assert_eq!(
            host.session_choice(&child).account_reference.as_deref(),
            Some("review-work")
        );
        let bound = setup.binding(&child).expect("the child is bound");
        assert_eq!(
            bound.guide_grant.map(|grant| grant.mode),
            Some(GrantMode::Area {
                area_id: area_id.clone()
            })
        );
        child_writes_its_area(&mut setup, &guide_id, &child, area_id);
    }

    // Every area row was written by its own child.
    let rows = setup
        .backend
        .call_now(ListGuideAreasRequest {
            repo_path: std::path::PathBuf::from(&setup.review.repo_root),
            guide_id: guide_id.clone(),
            version,
        })
        .areas;
    assert_eq!(rows.len(), areas.len());
    let children = host.child_sessions();
    for row in &rows {
        assert!(
            children
                .iter()
                .any(|(_, child)| row.area.session_id.as_ref() == Some(child)),
            "{row:?}"
        );
    }

    // Synthesis is asked of the conversation, reusing the areas' citation ids.
    settle_until(&mut setup, "synthesis is asked for", |setup| {
        setup
            .backend
            .host()
            .turns()
            .iter()
            .any(|(session, request)| *session == parent && request.text.contains("Synthesize"))
    });
    assert_only_the_greeting_is_the_reviewers(&setup, &parent);
    assert_eq!(stored(&setup, &guide_id).0, GuideStatus::Synthesizing);
    let reused = rows[0]
        .area
        .citations
        .keys()
        .next()
        .cloned()
        .expect("an area citation");
    assert!(write_as(
        &setup,
        &parent,
        &guide_id,
        &serde_json::json!([
            {"op": "put_section", "id": "s1", "body": "Every area [[1]].", "citations": [reused]},
            {"op": "set_status", "status": "complete"}
        ]),
    ));
    let synthesis = synthesis_text(&setup, &parent);
    run_turn(&mut setup, &parent, &synthesis);
    settle_until(&mut setup, "the fan-out ends", |setup| {
        setup
            .app()
            .review()
            .is_some_and(|review| !review.fan_out_running())
    });
    let record = setup
        .backend
        .call_now(GetGuideVersionRequest {
            repo_path: std::path::PathBuf::from(&setup.review.repo_root),
            guide_id,
            version: None,
        })
        .version
        .expect("version")
        .version;
    assert_eq!(record.status, GuideStatus::Complete);
    assert_eq!(
        record
            .citations
            .get(&reused)
            .map(|citation| citation.lines.clone()),
        rows[0]
            .area
            .citations
            .get(&reused)
            .map(|citation| citation.lines.clone()),
        "the synthesized guide reuses the area's checked citation"
    );
}

#[test]
fn stopping_stops_every_child_and_reopening_offers_resume_that_writes_the_missing_areas() {
    let config = GuideConfig {
        max_parallel: None,
        ..serial()
    };
    let mut setup = setup_with(backend(config), 170, 50, true);
    let parent = conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "children run", |setup| {
        progress(setup).is_some_and(|(_, _, generation)| {
            generation
                .areas
                .iter()
                .all(|area| area.status == GuideAreaStatus::Running)
        })
    });
    let (guide_id, _, generation) = progress(&setup).expect("progress");
    let children: Vec<String> = generation
        .areas
        .iter()
        .filter_map(|area| area.session_id.clone())
        .collect();
    assert_eq!(children.len(), generation.areas.len());

    // The first area is written before the stop.
    let first = generation.areas[0].area_id.clone();
    child_writes_its_area(&mut setup, &guide_id, &children[0], &first);
    settle_until(&mut setup, "the first area is ready", |setup| {
        stored(setup, &guide_id).1.areas[0].status == GuideAreaStatus::Complete
    });

    setup.scenario.key("shift+x");
    settle_until(&mut setup, "the version is stopped", |setup| {
        stored(setup, &guide_id).0 == GuideStatus::Cancelled
    });
    let cancelled = setup.backend.host().cancelled_turns();
    for session in children.iter().skip(1).chain(std::iter::once(&parent)) {
        assert!(
            cancelled.contains(session),
            "{session} stopped: {cancelled:?}"
        );
    }
    let (_, after) = stored(&setup, &guide_id);
    assert_eq!(
        after.areas[0].status,
        GuideAreaStatus::Complete,
        "written areas stay"
    );

    // Close the app and open it again over the same state: the guide offers to resume.
    setup.reopen(170, 50);
    let mut reopened = setup;
    let parent = conversation(&mut reopened);
    reopened.scenario.key("esc");
    reopened.settle();
    reopened.scenario.key("alt+g");
    settle_until(&mut reopened, "the guide is read", |setup| {
        progress(setup).is_some()
    });
    let screen = reopened.settle();
    let total = after.areas.len();
    assert!(
        screen.contains(&format!("1/{total} area")) && screen.contains("Resume"),
        "{}",
        screen.text()
    );
    let before = reopened.backend.host().child_sessions().len();
    reopened.scenario.key("f");
    settle_until(&mut reopened, "missing areas get new children", |setup| {
        setup.backend.host().child_sessions().len() == before + total - 1
    });
    for area in stored(&reopened, &guide_id).1.areas.iter().skip(1) {
        let child = area.session_id.clone().expect("a new child");
        assert!(
            reopened
                .backend
                .host()
                .child_sessions()
                .contains(&(parent.clone(), child.clone()))
        );
        child_writes_its_area(&mut reopened, &guide_id, &child, &area.area_id);
    }
    settle_until(&mut reopened, "resuming reaches synthesis", |setup| {
        setup
            .backend
            .host()
            .turns()
            .iter()
            .any(|(session, request)| *session == parent && request.text.contains("Synthesize"))
    });
}

#[test]
fn a_costly_fan_out_waits_for_confirmation_and_esc_drops_it() {
    let config = GuideConfig {
        confirm_above_tokens: 0,
        ..serial()
    };
    let mut setup = setup_with(backend(config), 170, 50, true);
    conversation(&mut setup);
    fan_out(&mut setup);
    let screen = setup.settle();
    assert!(screen.contains("Fan out:"), "{}", screen.text());
    assert!(screen.contains("on sonnet-test"), "{}", screen.text());
    assert_eq!(setup.backend.host().child_sessions().len(), 0);
    setup.scenario.key("esc");
    let screen = setup.settle();
    assert!(!screen.contains("Fan out:"), "{}", screen.text());

    setup.scenario.key("f");
    setup.settle();
    setup.scenario.key("enter");
    settle_until(&mut setup, "the confirmed fan-out starts", |setup| {
        !setup.backend.host().child_sessions().is_empty()
    });
}

#[test]
fn the_verifier_records_checks_that_render_beside_the_content_and_unsupported_ones_are_refreshed() {
    let config = GuideConfig {
        max_parallel: None,
        verify: VerifyMode::Always,
        ..serial()
    };
    let mut setup = setup_with(backend(config), 170, 50, true);
    let parent = conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "children run", |setup| {
        progress(setup).is_some_and(|(_, _, generation)| {
            generation
                .areas
                .iter()
                .all(|area| area.status == GuideAreaStatus::Running)
        })
    });
    let (guide_id, _, generation) = progress(&setup).expect("progress");
    for area in &generation.areas {
        let child = area.session_id.clone().expect("child");
        child_writes_its_area(&mut setup, &guide_id, &child, &area.area_id);
    }
    settle_until(&mut setup, "synthesis is asked for", |setup| {
        setup
            .backend
            .host()
            .turns()
            .iter()
            .any(|(session, request)| *session == parent && request.text.contains("Synthesize"))
    });
    assert!(write_as(
        &setup,
        &parent,
        &guide_id,
        &serde_json::json!([
            {"op": "put_section", "id": "s1", "body": "Retries back off before giving up."},
            {"op": "set_status", "status": "complete"}
        ]),
    ));
    let synthesis = synthesis_text(&setup, &parent);
    run_turn(&mut setup, &parent, &synthesis);
    settle_until(&mut setup, "the verifier runs", |setup| {
        setup.backend.host().turns().iter().any(|(_, request)| {
            request.agent.as_deref() == Some(crate::assistant::profile::GUIDE_VERIFIER_PROFILE_ID)
        })
    });
    let (verifier, _) = setup
        .backend
        .host()
        .turns()
        .into_iter()
        .find(|(_, request)| {
            request.agent.as_deref() == Some(crate::assistant::profile::GUIDE_VERIFIER_PROFILE_ID)
        })
        .expect("verifier turn");
    assert_eq!(
        setup
            .binding(&verifier)
            .and_then(|binding| binding.guide_grant)
            .map(|grant| grant.mode),
        Some(GrantMode::Verify)
    );
    assert!(
        !write_as(
            &setup,
            &verifier,
            &guide_id,
            &serde_json::json!([{"op": "put_section", "id": "s1", "body": "Rewritten."}]),
        ),
        "the verifier cannot change content"
    );
    assert!(write_as(
        &setup,
        &verifier,
        &guide_id,
        &serde_json::json!([{"op": "record_checks", "section": "s1", "checks": [
            {"claim": "Retries back off", "status": "unsupported", "note": "no backoff cited"}
        ]}]),
    ));
    run_turn(&mut setup, &verifier, "verify");
    settle_until(&mut setup, "unsupported claims are handed back", |setup| {
        setup
            .backend
            .host()
            .turns()
            .iter()
            .any(|(session, request)| *session == parent && request.text.contains("verifier found"))
    });
    assert_only_the_greeting_is_the_reviewers(&setup, &parent);
    // The check shows in the section, and its content stays.
    setup.scenario.key("alt+g");
    let screen = setup.settle();
    assert!(
        screen.contains("Retries back off before giving up."),
        "{}",
        screen.text()
    );
    assert!(screen.contains("unsupported"), "{}", screen.text());
}

/// Run `ops` on `guide_id` as `session` in the review `scenario` shows.
fn write_in(
    backend: &TestBackend,
    repo: &std::path::Path,
    session: &str,
    guide_id: &str,
    ops: &serde_json::Value,
) -> bool {
    let services = backend.services();
    let data = bcode_code_review::ReviewData::default();
    let mut tools = ReviewTools::new(&data, services.store());
    let opened = tools
        .open(repo, &ReviewRef::Session(session.to_owned()))
        .expect("bound review");
    let ops: Vec<GuideOp> = serde_json::from_value(ops.clone()).expect("ops");
    matches!(
        tools
            .guide_write(
                &opened,
                Some(session),
                guide_id,
                None,
                None,
                ops,
                &GuideConfig::default()
            )
            .expect("write ran"),
        GuideWriteOutcome::Written(_)
    )
}

#[test]
#[allow(clippy::too_many_lines)]
fn a_stack_of_three_layers_gets_one_layer_guide_each_linked_from_the_stack_guide() {
    use super::app::{create, fixture, settled};
    use super::publish::{layer, resume};
    use bcode_code_review_models::{GuideScope, ListReviewGuidesRequest, SectionKind};
    let fixture = fixture();
    let provider = crate::testing::fake_provider::FakeProvider::new(fixture.root());
    let backend = std::sync::Arc::new(
        backend(GuideConfig {
            max_parallel: None,
            ..serial()
        })
        .with_provider(provider),
    );
    let workspace = create(
        &backend,
        &fixture,
        "Stack",
        vec![layer(101), layer(102), layer(103)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    let host = backend.host();
    host.set_model_catalog(Ok(crate::host::ModelCatalog {
        default: Some(Ok(crate::host::ModelOption {
            model_id: PARENT_MODEL.into(),
            ..Default::default()
        })),
        providers: Vec::new(),
    }));
    scenario.key("ctrl+k");
    settled(&mut scenario);
    scenario.paste("Hello");
    scenario.key("enter");
    settled(&mut scenario);
    let (parent, _) = host.turns().last().cloned().expect("a turn");
    let deliver = |scenario: &mut crate::testing::harness::Scenario<crate::app::ReviewApp>,
                   session: &str,
                   snapshot: SessionViewSnapshot| {
        host.session_view(session)
            .expect("followed")
            .try_send(
                bcode_session_view::follow::SessionViewFollowUpdate::Snapshot(Box::new(snapshot)),
            )
            .expect("delivered");
        settled(scenario);
    };
    deliver(
        &mut scenario,
        &parent,
        snapshot(vec![user("Hello"), answer("Hi.")]),
    );
    scenario.key("esc");
    scenario.key("alt+g");
    settled(&mut scenario);
    scenario.key("f");
    let started = |scenario: &crate::testing::harness::Scenario<crate::app::ReviewApp>| {
        scenario
            .surface()
            .review()
            .and_then(|review| review.guide())
            .and_then(|guide| {
                matches!(guide.guide.scope, GuideScope::Stack { .. })
                    .then(|| guide.version.generation.clone())
                    .flatten()
                    .filter(|generation| {
                        generation
                            .areas
                            .iter()
                            .all(|area| area.status == GuideAreaStatus::Running)
                    })
                    .map(|generation| (guide.guide.guide_id.clone(), generation))
            })
    };
    for _ in 0..20 {
        if started(&scenario).is_some() {
            break;
        }
        settled(&mut scenario);
    }
    let (stack_id, generation) = started(&scenario).unwrap_or_else(|| {
        let screen = scenario.frame();
        let review = scenario.surface().review().expect("review");
        panic!(
            "a stack guide fans out per layer; status={:?}, phase={:?}, guide={:?}\n{}",
            review.status(),
            review.fan_out_phase(),
            review
                .guide()
                .map(|active| (&active.guide.scope, &active.version.generation)),
            screen.text(),
        );
    });
    assert!(generation.areas.len() >= 3, "{generation:?}");
    let repo = fixture.root().to_path_buf();
    for area in &generation.areas {
        let child = area.session_id.clone().expect("child");
        let layer_guide = area.guide_id.clone().expect("the layer's own guide");
        assert_eq!(
            setup_grant(&backend, &repo, &child),
            Some((layer_guide.clone(), GrantMode::Generate))
        );
        assert!(write_in(
            &backend,
            &repo,
            &child,
            &layer_guide,
            &serde_json::json!([
                {"op": "put_section", "id": "s1", "kind": "purpose", "title": "Purpose", "body": format!("What {} adds.", area.title)},
                {"op": "set_status", "status": "complete"}
            ]),
        ));
        let mut running = snapshot(vec![user("write")]);
        running.runtime.active_turn_id = Some("turn-1".to_owned());
        deliver(&mut scenario, &child, running);
        deliver(
            &mut scenario,
            &child,
            snapshot(vec![user("write"), answer("Done.")]),
        );
    }
    for _ in 0..20 {
        if host
            .turns()
            .iter()
            .any(|(session, request)| *session == parent && request.text.contains("layer guides"))
        {
            break;
        }
        settled(&mut scenario);
    }
    assert!(
        host.turns()
            .iter()
            .any(|(session, request)| *session == parent && request.text.contains("layer guides")),
        "the conversation is asked to write the stack guide"
    );
    let stack = backend
        .call_now(GetGuideVersionRequest {
            repo_path: repo,
            guide_id: stack_id.clone(),
            version: None,
        })
        .version
        .expect("stack version")
        .version;
    let links: Vec<String> = stack
        .section("layers")
        .expect("the Layers section")
        .children
        .iter()
        .filter_map(|section| match &section.kind {
            SectionKind::LayerLink { guide_id, .. } => Some(guide_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        links,
        generation
            .areas
            .iter()
            .filter_map(|area| area.guide_id.clone())
            .collect::<Vec<_>>()
    );
    let scope = crate::notes::NoteScope::for_workspace(&workspace);
    let guides = backend
        .call_now(ListReviewGuidesRequest {
            repo_path: scope.repo_path,
            target: scope.target,
            scope: scope.scope,
            include_archived: false,
        })
        .guides;
    for link in &links {
        let layer = guides
            .iter()
            .find(|record| record.guide.guide_id == *link)
            .expect("the layer guide");
        assert_eq!(
            layer.guide.parent_guide_id.as_deref(),
            Some(stack_id.as_str())
        );
    }

    // The conversation's synthesis turn ends: the stack guide is complete and the run ends.
    let synthesis = host
        .turns()
        .iter()
        .rev()
        .find(|(session, request)| *session == parent && request.text.contains("layer guides"))
        .map(|(_, request)| request.text.clone())
        .expect("synthesis text");
    let mut items = vec![user("Hello"), answer("Hi."), user(&synthesis)];
    let mut running = snapshot(items.clone());
    running.runtime.active_turn_id = Some("turn-synthesis".to_owned());
    deliver(&mut scenario, &parent, running);
    items.push(answer("Synthesized."));
    deliver(&mut scenario, &parent, snapshot(items));
    let stack_status = |backend: &TestBackend| {
        backend
            .call_now(GetGuideVersionRequest {
                repo_path: fixture.root().to_path_buf(),
                guide_id: stack_id.clone(),
                version: None,
            })
            .version
            .expect("stack version")
            .version
            .status
    };
    for _ in 0..20 {
        if stack_status(&backend) == GuideStatus::Complete {
            break;
        }
        settled(&mut scenario);
    }
    assert_eq!(stack_status(&backend), GuideStatus::Complete);
    assert!(
        scenario
            .surface()
            .review()
            .is_some_and(|review| !review.fan_out_running()),
        "the fan-out ends with the synthesis"
    );

    // Stepping through the layers shows each layer's own guide (`guide.follow_layer`).
    let shown = |scenario: &crate::testing::harness::Scenario<crate::app::ReviewApp>| {
        scenario
            .surface()
            .review()
            .and_then(|review| review.guide())
            .map(|guide| guide.guide.guide_id.clone())
    };
    scenario.key("esc");
    settled(&mut scenario);
    let mut seen: Vec<String> = Vec::new();
    for _ in 0..links.len() {
        scenario.key(".");
        let fresh = |scenario: &crate::testing::harness::Scenario<crate::app::ReviewApp>| {
            shown(scenario).filter(|id| links.contains(id) && !seen.contains(id))
        };
        for _ in 0..10 {
            if fresh(&scenario).is_some() {
                break;
            }
            settled(&mut scenario);
        }
        let id = fresh(&scenario).unwrap_or_else(|| {
            panic!(
                "{:?} after {seen:?}: {}",
                shown(&scenario),
                settled(&mut scenario).text()
            )
        });
        seen.push(id);
    }
    let mut expected = links;
    expected.sort();
    seen.sort();
    assert_eq!(seen, expected, "every layer's guide is shown in turn");
}

/// The guide grant `session`'s binding records: its guide and mode.
fn setup_grant(
    backend: &TestBackend,
    repo: &std::path::Path,
    session: &str,
) -> Option<(String, GrantMode)> {
    backend
        .call_now(bcode_code_review_models::GetReviewAssistantRequest {
            repo_path: repo.to_path_buf(),
            lookup: bcode_code_review_models::ReviewAssistantLookup::Session {
                session_id: session.to_owned(),
            },
        })
        .binding?
        .guide_grant
        .map(|grant| (grant.guide_id, grant.mode))
}

#[test]
fn synthesis_waits_for_its_own_turn_while_the_reviewer_chats() {
    let mut setup = setup_with(backend(serial()), 170, 50, true);
    let parent = conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "the fan-out starts", |setup| {
        progress(setup).is_some() && !setup.backend.host().child_sessions().is_empty()
    });
    let (guide_id, _, generation) = progress(&setup).expect("progress");
    let areas: Vec<String> = generation
        .areas
        .iter()
        .map(|area| area.area_id.clone())
        .collect();
    // The reviewer's own turn runs while the last area is written.
    let chat = vec![user("Hello"), answer("Hi."), user("What is left?")];
    for (index, area_id) in areas.iter().enumerate() {
        settle_until(&mut setup, "the area's child runs", |setup| {
            child_of(setup, area_id).is_some()
        });
        if index + 1 == areas.len() {
            let mut running = snapshot(chat.clone());
            running.runtime.active_turn_id = Some("turn-chat".to_owned());
            setup.deliver(&parent, running);
        }
        let child = child_of(&setup, area_id).expect("child");
        child_writes_its_area(&mut setup, &guide_id, &child, area_id);
    }
    let asked = |setup: &Setup| {
        setup
            .backend
            .host()
            .turns()
            .iter()
            .any(|(session, request)| *session == parent && request.text.contains("Synthesize"))
    };
    for _ in 0..4 {
        setup.settle();
    }
    assert!(
        !asked(&setup),
        "the synthesis waits while the reviewer's turn runs"
    );

    // The reviewer's turn ends: the synthesis is sent, and the run waits for its turn.
    let mut ended = chat;
    ended.push(answer("Two areas."));
    setup.deliver(&parent, snapshot(ended.clone()));
    settle_until(&mut setup, "synthesis is asked for", asked);
    for _ in 0..4 {
        setup.settle();
    }
    assert!(
        setup
            .app()
            .review()
            .is_some_and(crate::surface::ReviewSurface::fan_out_running),
        "the reviewer's turn ending does not end the synthesis"
    );
    assert_eq!(stored(&setup, &guide_id).0, GuideStatus::Synthesizing);

    // Its own turn ends: the version is complete.
    let synthesis = synthesis_text(&setup, &parent);
    ended.push(user(&synthesis));
    let mut running = snapshot(ended.clone());
    running.runtime.active_turn_id = Some("turn-synthesis".to_owned());
    setup.deliver(&parent, running);
    ended.push(answer("Synthesized."));
    setup.deliver(&parent, snapshot(ended));
    settle_until(&mut setup, "the fan-out ends", |setup| {
        setup
            .app()
            .review()
            .is_some_and(|review| !review.fan_out_running())
    });
    assert_eq!(stored(&setup, &guide_id).0, GuideStatus::Complete);
}

#[test]
fn stop_while_a_child_is_being_created_stops_that_child_too() {
    let mut setup = setup_with(backend(serial()), 170, 50, true);
    let parent = conversation(&mut setup);
    setup.scenario.key("esc");
    setup.settle();
    setup.scenario.key("alt+g");
    setup.settle();
    setup.scenario.key("f");
    // Step until the run is on screen and its first child's creation is queued, not run.
    for _ in 0..40 {
        let running = setup
            .app()
            .review()
            .is_some_and(crate::surface::ReviewSurface::fan_out_running);
        if running
            && setup.backend.host().child_sessions().is_empty()
            && setup.scenario.host().pending_tasks() > 0
        {
            break;
        }
        setup.scenario.step_async();
    }
    assert_eq!(setup.backend.host().child_sessions().len(), 0);

    // Stop before the child's creation ran: the creation finishes after the run was read.
    setup.scenario.key("shift+x");
    setup.settle();
    let (_, child) = setup
        .backend
        .host()
        .child_sessions()
        .first()
        .cloned()
        .expect("the child was created");
    let (guide_id, _, _) = progress(&setup).expect("progress");
    settle_until(&mut setup, "the version is stopped", |setup| {
        stored(setup, &guide_id).0 == GuideStatus::Cancelled
    });
    settle_until(&mut setup, "the late child is stopped", |setup| {
        setup.backend.host().cancelled_turns().contains(&child)
    });
    let (_, generation) = stored(&setup, &guide_id);
    assert!(
        generation
            .areas
            .iter()
            .all(|area| area.status != GuideAreaStatus::Running),
        "no area of a stopped version shows running: {generation:?}"
    );
    assert!(
        setup.backend.host().cancelled_turns().contains(&parent),
        "the conversation's turn is stopped"
    );
    assert!(
        setup
            .app()
            .review()
            .is_some_and(|review| !review.fan_out_running())
    );
}

#[test]
fn a_guide_message_with_the_last_turns_text_waits_for_its_own_turn() {
    let mut setup = setup_with(backend(serial()), 170, 50, true);
    let parent = conversation(&mut setup);
    let host = setup.backend.host();
    let ui = host.context();
    let grant = |guide: &str| bcode_code_review_models::GuideGrant {
        guide_id: guide.to_owned(),
        version: None,
        mode: GrantMode::Generate,
    };
    // The conversation's last turn asked "Hello"; a guide message asks it again, then another
    // guide message with another grant waits for that second turn to end.
    setup
        .scenario
        .surface_mut()
        .send_guide_message("Hello", Some(grant("guide-a")), &ui);
    setup.settle();
    setup
        .scenario
        .surface_mut()
        .send_guide_message("Next", Some(grant("guide-b")), &ui);
    for _ in 0..4 {
        setup.settle();
    }
    let sent = |text: &str| {
        host.turns()
            .iter()
            .filter(|(session, request)| *session == parent && request.text == text)
            .count()
    };
    assert_eq!(sent("Hello"), 2, "the second Hello is sent");
    assert_eq!(
        sent("Next"),
        0,
        "the earlier Hello turn does not end the second one"
    );

    // The second Hello's own turn runs and ends: the held message is sent.
    let mut items = vec![user("Hello"), answer("Hi."), user("Hello")];
    let mut running = snapshot(items.clone());
    running.runtime.active_turn_id = Some("turn-2".to_owned());
    setup.deliver(&parent, running);
    assert_eq!(sent("Next"), 0, "held while the turn runs");
    items.push(answer("Hi again."));
    setup.deliver(&parent, snapshot(items));
    settle_until(&mut setup, "the held message is sent", |_| {
        sent("Next") == 1
    });
}

/// Children write every area of a serial fan-out; `before_last` runs once the last child
/// exists, before it writes.
fn write_every_area(setup: &mut Setup, before_last: impl FnOnce(&mut Setup)) -> String {
    settle_until(setup, "the fan-out starts", |setup| {
        progress(setup).is_some() && !setup.backend.host().child_sessions().is_empty()
    });
    let (guide_id, _, generation) = progress(setup).expect("progress");
    let areas: Vec<String> = generation
        .areas
        .iter()
        .map(|area| area.area_id.clone())
        .collect();
    let mut before_last = Some(before_last);
    for (index, area_id) in areas.iter().enumerate() {
        settle_until(setup, "the area's child runs", |setup| {
            child_of(setup, area_id).is_some()
        });
        if index + 1 == areas.len()
            && let Some(before_last) = before_last.take()
        {
            before_last(setup);
        }
        let child = child_of(setup, area_id).expect("child");
        child_writes_its_area(setup, &guide_id, &child, area_id);
    }
    guide_id
}

#[test]
fn a_synthesis_message_that_fails_marks_the_run_and_f_retries_it() {
    let mut setup = setup_with(backend(serial()), 170, 50, true);
    let parent = conversation(&mut setup);
    fan_out(&mut setup);
    let guide_id = write_every_area(&mut setup, |setup| {
        setup.backend.host().fail_next_submit("unavailable");
    });
    let asked = |setup: &Setup| {
        setup
            .backend
            .host()
            .turns()
            .iter()
            .filter(|(session, request)| *session == parent && request.text.contains("Synthesize"))
            .count()
    };
    let screen = {
        settle_until(&mut setup, "the failure shows", |setup| {
            setup
                .scenario
                .surface()
                .review()
                .and_then(crate::surface::ReviewSurface::fan_out_phase)
                .is_some_and(|phase| phase.starts_with("synthesis not sent"))
        });
        setup.settle()
    };
    assert_eq!(asked(&setup), 0, "the failed message was not recorded");
    assert!(
        screen.text().contains("Retry synthesis"),
        "{}",
        screen.text()
    );
    assert!(
        setup
            .app()
            .review()
            .is_some_and(crate::surface::ReviewSurface::fan_out_running),
        "the run waits for a retry"
    );

    // `f` in the guide asks again; the synthesis turn ends and the version is complete.
    setup.scenario.key("esc");
    setup.settle();
    // The guide toggle opens, focuses or closes the panel: press it until the guide has focus.
    for _ in 0..3 {
        let screen = setup.settle();
        if screen
            .row_text(screen.height() - 1)
            .contains("next citation")
        {
            break;
        }
        setup.scenario.key("alt+g");
    }
    setup.scenario.key("f");
    settle_until(&mut setup, "synthesis is asked again", |setup| {
        asked(setup) == 1
    });
    let synthesis = synthesis_text(&setup, &parent);
    let mut items = vec![user("Hello"), answer("Hi."), user(&synthesis)];
    let mut running = snapshot(items.clone());
    running.runtime.active_turn_id = Some("turn-synthesis".to_owned());
    setup.deliver(&parent, running);
    items.push(answer("Synthesized."));
    setup.deliver(&parent, snapshot(items));
    settle_until(&mut setup, "the fan-out ends", |setup| {
        setup
            .app()
            .review()
            .is_some_and(|review| !review.fan_out_running())
    });
    assert_eq!(stored(&setup, &guide_id).0, GuideStatus::Complete);
}

#[test]
#[allow(clippy::too_many_lines)]
fn resuming_adopts_children_still_recorded_running_instead_of_starting_new_ones() {
    let mut setup = setup_with(
        backend(GuideConfig {
            max_parallel: None,
            ..serial()
        }),
        170,
        50,
        true,
    );
    conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "every child runs", |setup| {
        progress(setup).is_some_and(|(_, _, generation)| {
            generation.areas.len() >= 2
                && generation
                    .areas
                    .iter()
                    .all(|area| area.status == GuideAreaStatus::Running)
        })
    });
    let (guide_id, _, _) = progress(&setup).expect("progress");
    let (_, generation) = stored(&setup, &guide_id);
    let children: Vec<(String, String)> = generation
        .areas
        .iter()
        .map(|area| {
            (
                area.area_id.clone(),
                area.session_id.clone().expect("a running child"),
            )
        })
        .collect();
    let (first_area, first) = children[0].clone();
    let (second_area, second) = children[1].clone();
    // While the app is closed, the first child writes its area and ends.
    let (path, line) = cited_line(&setup);
    assert!(write_as(
        &setup,
        &first,
        &guide_id,
        &serde_json::json!([{"op": "area_result", "area_id": first_area, "sections": [
            {"id": "a1", "kind": "step", "title": "Area one", "body": "Changes here [[1]].",
             "citations": [{"path": path, "side": "new", "start_line": line, "end_line": line}]}
        ]}]),
    ));

    setup.reopen(170, 50);
    conversation(&mut setup);
    setup.scenario.key("esc");
    setup.settle();
    setup.scenario.key("alt+g");
    settle_until(&mut setup, "the guide is read", |setup| {
        progress(setup).is_some()
    });
    let before = setup.backend.host().child_sessions().len();
    setup.scenario.key("f");
    setup.settle();
    // The first child already finished; the second still runs; the rest end without writing.
    setup.deliver(&first, snapshot(vec![user("write"), answer("Done.")]));
    let mut running = snapshot(vec![user("write")]);
    running.runtime.active_turn_id = Some("turn-1".to_owned());
    setup.deliver(&second, running);
    for (_, child) in &children[2..] {
        setup.deliver(child, snapshot(vec![user("write"), answer("Gave up.")]));
    }
    settle_until(&mut setup, "the finished child's area is ready", |setup| {
        stored(setup, &guide_id)
            .1
            .area(&first_area)
            .is_some_and(|area| area.status == GuideAreaStatus::Complete)
    });
    let (_, generation) = stored(&setup, &guide_id);
    let area = generation.area(&second_area).expect("second area");
    assert_eq!(
        (area.status, area.session_id.as_deref()),
        (GuideAreaStatus::Running, Some(second.as_str())),
        "the running child keeps its area"
    );
    let cancelled = setup.backend.host().cancelled_turns();
    assert!(
        !cancelled.contains(&first) && !cancelled.contains(&second),
        "adopted children are not stopped: {cancelled:?}"
    );
    for (area_id, child) in &children[2..] {
        settle_until(&mut setup, "an unwritten area gets a new child", |setup| {
            stored(setup, &guide_id)
                .1
                .area(area_id)
                .and_then(|area| area.session_id.clone())
                .is_some_and(|session| session != *child)
        });
        assert!(
            setup.backend.host().cancelled_turns().contains(child),
            "a child that ended without writing is stopped"
        );
    }
    let new = setup.backend.host().child_sessions().len() - before;
    assert_eq!(
        new,
        children.len() - 2,
        "only unwritten areas get new children"
    );

    // The adopted child writes its area and ends: it counts like any other.
    child_writes_its_area(&mut setup, &guide_id, &second, &second_area);
    settle_until(&mut setup, "the adopted child's area is ready", |setup| {
        stored(setup, &guide_id)
            .1
            .area(&second_area)
            .is_some_and(|area| area.status == GuideAreaStatus::Complete)
    });
}

/// Run the palette command whose description starts with `description`.
fn palette(setup: &mut Setup, description: &str) {
    setup.scenario.key(":");
    setup.settle();
    setup.scenario.paste(description);
    setup.settle();
    setup.scenario.key("enter");
    setup.settle();
}

#[test]
fn review_wide_bypass_starts_guide_agents_in_it_unless_they_are_left_out() {
    use bcode_session_models::TurnPermissionMode;
    for include_guides in [true, false] {
        let mut setup = setup_with(backend(serial()), 170, 50, true);
        let parent = conversation(&mut setup);
        setup.scenario.key("esc");
        setup.settle();
        if !include_guides {
            palette(&mut setup, "Permission bypass: include guide agents");
        }
        let review = "Permission bypass: step this review's agents in or out";
        palette(&mut setup, review);
        palette(&mut setup, review);
        let host = setup.backend.host();
        assert_eq!(host.permission_mode(&parent), TurnPermissionMode::Bypass);
        // The review has the keyboard already: open the guide panel and fan out.
        setup.scenario.key("alt+g");
        setup.settle();
        setup.scenario.key("f");
        setup.settle();
        settle_until(&mut setup, "the fan-out starts", |setup| {
            !setup.backend.host().child_sessions().is_empty()
        });
        let (_, child) = host.child_sessions()[0].clone();
        assert_eq!(
            host.permission_mode(&child),
            if include_guides {
                TurnPermissionMode::Bypass
            } else {
                TurnPermissionMode::Enforce
            },
            "guide agents included: {include_guides}"
        );
    }
}

#[test]
fn the_assistant_conversation_steps_in_and_out_and_its_chip_says_so() {
    use bcode_session_models::TurnPermissionMode;
    let mut setup = setup_with(backend(serial()), 170, 50, true);
    let parent = conversation(&mut setup);
    setup.scenario.key("esc");
    setup.settle();
    let conversation_bypass = "Assistant: Permission bypass: step this conversation";
    palette(&mut setup, conversation_bypass);
    let host = setup.backend.host();
    assert_eq!(
        host.permission_mode(&parent),
        TurnPermissionMode::Enforce,
        "asked first"
    );
    palette(&mut setup, conversation_bypass);
    assert_eq!(host.permission_mode(&parent), TurnPermissionMode::Bypass);

    // The chip follows the session's reported mode.
    let mut reported = snapshot(vec![user("Hello"), answer("Hi.")]);
    reported.runtime.permission_mode = Some(TurnPermissionMode::Bypass);
    setup.deliver(&parent, reported);
    let screen = setup.settle();
    assert!(screen.contains("⚠ bypass"), "{}", screen.text());

    palette(&mut setup, conversation_bypass);
    assert_eq!(host.permission_mode(&parent), TurnPermissionMode::Enforce);
}

/// Give the guide panel the keyboard: the guide toggle opens, focuses or closes it.
fn focus_guide(setup: &mut Setup) {
    setup.scenario.key("esc");
    setup.settle();
    for _ in 0..3 {
        let screen = setup.settle();
        if screen
            .row_text(screen.height() - 1)
            .contains("next citation")
        {
            return;
        }
        setup.scenario.key("alt+g");
    }
}

/// Whether the conversation `parent` was asked to synthesize, and how many times.
fn synthesis_asked(setup: &Setup, parent: &str) -> usize {
    setup
        .backend
        .host()
        .turns()
        .iter()
        .filter(|(session, request)| session == parent && request.text.contains("Synthesize"))
        .count()
}

#[test]
#[allow(clippy::too_many_lines)]
fn an_area_left_unwritten_makes_the_guide_incomplete_and_synthesis_waits_for_the_reviewer() {
    let mut setup = setup_with(backend(serial()), 170, 50, true);
    let parent = conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "the fan-out starts", |setup| {
        progress(setup).is_some() && !setup.backend.host().child_sessions().is_empty()
    });
    let (guide_id, _, generation) = progress(&setup).expect("progress");
    let areas: Vec<String> = generation
        .areas
        .iter()
        .map(|area| area.area_id.clone())
        .collect();
    for (index, area_id) in areas.iter().enumerate() {
        settle_until(&mut setup, "the area's child runs", |setup| {
            child_of(setup, area_id).is_some()
        });
        let child = child_of(&setup, area_id).expect("child");
        if index == 0 {
            // The first child ends without writing its area.
            run_turn(&mut setup, &child, "write your area");
        } else {
            child_writes_its_area(&mut setup, &guide_id, &child, area_id);
        }
    }
    settle_until(&mut setup, "the version is incomplete", |setup| {
        matches!(stored(setup, &guide_id).0, GuideStatus::Incomplete { .. })
    });
    let (status, generation) = stored(&setup, &guide_id);
    let message = status.message().unwrap_or_default().to_owned();
    assert!(
        message.starts_with(&format!("1 of {} area", areas.len())),
        "{message}"
    );
    assert_eq!(
        synthesis_asked(&setup, &parent),
        0,
        "a guide missing an area is not synthesized as if complete"
    );
    assert_eq!(generation.areas[0].status, GuideAreaStatus::Failed);
    assert!(
        setup
            .app()
            .review()
            .is_some_and(|review| !review.fan_out_running())
    );
    focus_guide(&mut setup);
    let screen = setup.settle();
    assert!(
        screen.contains("incomplete") && screen.contains("Resume"),
        "{}",
        screen.text()
    );

    // The reviewer continues without the missing area: the guide is synthesized from what
    // exists, told what is missing, and stays incomplete.
    setup.scenario.key("shift+f");
    settle_until(&mut setup, "synthesis is asked for", |setup| {
        synthesis_asked(setup, &parent) == 1
    });
    let synthesis = synthesis_text(&setup, &parent);
    assert!(
        synthesis.contains("continue without the rest"),
        "{synthesis}"
    );
    assert!(write_as(
        &setup,
        &parent,
        &guide_id,
        &serde_json::json!([{"op": "set_status", "status": "complete"}]),
    ));
    let mut items = vec![user("Hello"), answer("Hi."), user(&synthesis)];
    let mut running = snapshot(items.clone());
    running.runtime.active_turn_id = Some("turn-synthesis".to_owned());
    setup.deliver(&parent, running);
    items.push(answer("Synthesized."));
    setup.deliver(&parent, snapshot(items));
    settle_until(&mut setup, "the fan-out ends", |setup| {
        setup
            .app()
            .review()
            .is_some_and(|review| !review.fan_out_running())
    });
    assert!(
        matches!(stored(&setup, &guide_id).0, GuideStatus::Incomplete { .. }),
        "{:?}",
        stored(&setup, &guide_id).0
    );
}

#[test]
fn a_configured_token_cap_pauses_the_run_without_cancelling_and_resume_carries_on() {
    let config = GuideConfig {
        budget_tokens: Some(10_000),
        ..serial()
    };
    let mut setup = setup_with(backend(config), 170, 50, true);
    let parent = conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "the fan-out starts", |setup| {
        progress(setup).is_some() && !setup.backend.host().child_sessions().is_empty()
    });
    let (guide_id, _, generation) = progress(&setup).expect("progress");
    let first = generation.areas[0].area_id.clone();
    settle_until(&mut setup, "the first child runs", |setup| {
        child_of(setup, &first).is_some()
    });
    let child = child_of(&setup, &first).expect("child");

    // The child spends past the cap in uncached input and output (most input was cached),
    // writes its area, and ends.
    let (path, line) = cited_line(&setup);
    assert!(write_as(
        &setup,
        &child,
        &guide_id,
        &serde_json::json!([{"op": "area_result", "area_id": first, "sections": [
            {"id": "a1", "kind": "step", "title": "Area", "body": "Changes here [[1]].",
             "citations": [{"path": path, "side": "new", "start_line": line, "end_line": line}]}
        ]}]),
    ));
    let spent = |mut view: SessionViewSnapshot| {
        view.runtime.cumulative_metered_tokens = 412_000;
        view.runtime.token_breakdown = Some(bcode_session_models::SessionTokenBreakdown {
            uncached_input: 9_000,
            cached_input: 400_000,
            output: 3_000,
        });
        view
    };
    let mut running = spent(snapshot(vec![user("write your area")]));
    running.runtime.active_turn_id = Some("turn-1".to_owned());
    setup.deliver(&child, running);
    setup.deliver(
        &child,
        spent(snapshot(vec![user("write your area"), answer("Done.")])),
    );
    settle_until(&mut setup, "the run pauses at its cap", |setup| {
        matches!(stored(setup, &guide_id).0, GuideStatus::Incomplete { .. })
    });
    let (status, generation) = stored(&setup, &guide_id);
    assert!(
        status
            .message()
            .is_some_and(|message| message.starts_with("paused at the token cap")),
        "{status:?}"
    );
    assert_eq!(generation.areas[0].uncached_input_tokens, 9_000);
    assert_eq!(generation.areas[0].cached_input_tokens, 400_000);
    assert_eq!(generation.capped_tokens(), 12_000);
    assert!(
        generation
            .areas
            .iter()
            .skip(1)
            .all(|area| area.status == GuideAreaStatus::Queued),
        "queued areas are kept, never cancelled: {generation:?}"
    );
    let children = setup.backend.host().child_sessions().len();
    assert_eq!(children, 1, "nothing new starts past the cap");
    assert_eq!(synthesis_asked(&setup, &parent), 0);

    // Resume raises the cap by the configured amount and carries on.
    focus_guide(&mut setup);
    setup.scenario.key("f");
    settle_until(&mut setup, "the run carries on", |setup| {
        setup.backend.host().child_sessions().len() > children
            || synthesis_asked(setup, &parent) > 0
    });
    let (_, generation) = stored(&setup, &guide_id);
    assert_eq!(generation.paused, None);
    assert_eq!(generation.budget_tokens, Some(22_000));
}

/// Every child starts at once, and running areas are read from durable state on every pump.
fn eager() -> GuideConfig {
    GuideConfig {
        confirm_above_tokens: u64::MAX,
        verify: VerifyMode::Never,
        ..GuideConfig::default()
    }
}

fn reconcile_at_once(setup: &mut Setup) {
    setup
        .scenario
        .surface_mut()
        .review_mut()
        .expect("review")
        .set_fan_out_reconcile_every(Some(std::time::Duration::ZERO));
}

#[test]
fn every_child_starts_at_once_with_its_files_and_tool_arguments_given() {
    let mut setup = setup_with(backend(eager()), 170, 50, true);
    conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "every child runs", |setup| {
        progress(setup).is_some_and(|(_, _, generation)| {
            generation
                .areas
                .iter()
                .all(|area| area.status == GuideAreaStatus::Running)
        })
    });
    let (guide_id, version, generation) = progress(&setup).expect("progress");
    assert!(generation.areas.len() >= 2, "{generation:?}");
    assert_eq!(generation.max_parallel, None, "no limit unless configured");
    let host = setup.backend.host();
    assert_eq!(host.child_sessions().len(), generation.areas.len());
    for area in &generation.areas {
        let child = area.session_id.clone().expect("child");
        let (_, request) = host
            .turns()
            .into_iter()
            .find(|(session, _)| *session == child)
            .expect("the child's turn");
        let context = request
            .context
            .iter()
            .find(|block| block.label == crate::guide::fanout::WRITER_CONTEXT_LABEL)
            .unwrap_or_else(|| panic!("the child starts with its context: {request:?}"));
        assert!(!context.request_only, "stored, so every round re-sends it");
        assert!(
            area.paths
                .iter()
                .any(|path| context.text.contains(path.trim_end_matches('/'))),
            "its files are listed: {}",
            context.text
        );
        assert!(
            context.text.contains(&format!(
                "\"guide_id\": \"{guide_id}\", \"version\": {version}, \"ops\": [{{\"op\": \"area_result\", \"area_id\": \"{}\"",
                area.area_id
            )),
            "the exact write arguments: {}",
            context.text
        );
        assert!(context.text.contains("code_review.file_diff {\"path\""));
    }
}

#[test]
fn an_area_whose_finish_the_live_view_missed_is_finished_from_durable_state() {
    let mut setup = setup_with(backend(eager()), 170, 50, true);
    conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "every child runs", |setup| {
        progress(setup).is_some_and(|(_, _, generation)| {
            generation
                .areas
                .iter()
                .all(|area| area.status == GuideAreaStatus::Running)
        })
    });
    reconcile_at_once(&mut setup);
    let (guide_id, _, generation) = progress(&setup).expect("progress");
    let host = setup.backend.host();
    let (path, line) = cited_line(&setup);
    for (index, area) in generation.areas.iter().enumerate() {
        let child = area.session_id.clone().expect("child");
        if index == 0 {
            // Bcode reports nothing about this child, and no live update arrives: only its
            // written area says it is done.
            assert!(write_as(
                &setup,
                &child,
                &guide_id,
                &serde_json::json!([{"op": "area_result", "area_id": area.area_id, "sections": [
                    {"id": "a1", "kind": "step", "title": "Area", "body": "Here [[1]].",
                     "citations": [{"path": path, "side": "new", "start_line": line, "end_line": line}]}
                ]}]),
            ));
        } else {
            // These children ended without writing, and the live view never saw them end.
            host.set_session_idle(&child, true);
        }
    }
    settle_until(&mut setup, "every area is done", |setup| {
        stored(setup, &guide_id)
            .1
            .areas
            .iter()
            .all(|area| area.status.is_terminal())
    });
    let (status, after) = stored(&setup, &guide_id);
    assert_eq!(after.areas[0].status, GuideAreaStatus::Complete);
    for area in after.areas.iter().skip(1) {
        assert_eq!(area.status, GuideAreaStatus::Failed, "{area:?}");
    }
    assert!(
        matches!(status, GuideStatus::Incomplete { .. }),
        "the missing areas are named, not synthesized over: {status:?}"
    );
}

#[test]
fn a_child_stopped_by_a_rate_limit_is_queued_again_and_the_run_backs_off() {
    let mut setup = setup_with(backend(eager()), 170, 50, true);
    conversation(&mut setup);
    fan_out(&mut setup);
    settle_until(&mut setup, "every child runs", |setup| {
        progress(setup).is_some_and(|(_, _, generation)| {
            generation
                .areas
                .iter()
                .all(|area| area.status == GuideAreaStatus::Running)
        })
    });
    let (guide_id, _, generation) = progress(&setup).expect("progress");
    let children = setup.backend.host().child_sessions().len();
    let child = generation.areas[0].session_id.clone().expect("child");
    let mut failed = snapshot(vec![user("write your area")]);
    failed.runtime.last_turn_outcome =
        Some(bcode_session_models::ModelTurnOutcome::ProviderUnavailable);
    failed.runtime.last_turn_message =
        Some("HTTP 429 Too Many Requests: rate limit reached".to_owned());
    setup.deliver(&child, failed);
    settle_until(&mut setup, "the area is queued again", |setup| {
        stored(setup, &guide_id).1.areas[0].status == GuideAreaStatus::Queued
    });
    let (_, after) = stored(&setup, &guide_id);
    assert_eq!(after.areas[0].session_id, None);
    assert!(
        after.areas[0]
            .message
            .as_deref()
            .is_some_and(|message| message.contains("overloaded")),
        "{:?}",
        after.areas[0]
    );
    for _ in 0..5 {
        setup.settle();
    }
    assert_eq!(
        setup.backend.host().child_sessions().len(),
        children,
        "nothing starts again until the backoff passes"
    );
    assert_eq!(
        stored(&setup, &guide_id).1.areas[0].status,
        GuideAreaStatus::Queued
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn a_second_fan_out_reuses_unchanged_layer_guides_and_synthesis_reads_them_in_one_call() {
    use super::app::{create, fixture, settled};
    use super::publish::{layer, resume};
    use bcode_code_review_models::GuideScope;
    type Shown = crate::testing::harness::Scenario<crate::app::ReviewApp>;
    let fixture = fixture();
    let provider = crate::testing::fake_provider::FakeProvider::new(fixture.root());
    let backend = std::sync::Arc::new(backend(eager()).with_provider(provider));
    let workspace = create(
        &backend,
        &fixture,
        "Stack",
        vec![layer(101), layer(102), layer(103)],
    );
    let mut scenario = resume(&fixture, &backend, &workspace.id);
    let host = backend.host();
    host.set_model_catalog(Ok(crate::host::ModelCatalog {
        default: Some(Ok(crate::host::ModelOption {
            model_id: PARENT_MODEL.into(),
            ..Default::default()
        })),
        providers: Vec::new(),
    }));
    scenario.key("ctrl+k");
    settled(&mut scenario);
    scenario.paste("Hello");
    scenario.key("enter");
    settled(&mut scenario);
    let (parent, _) = host.turns().last().cloned().expect("a turn");
    let deliver = |scenario: &mut Shown, session: &str, snapshot: SessionViewSnapshot| {
        host.session_view(session)
            .expect("followed")
            .try_send(
                bcode_session_view::follow::SessionViewFollowUpdate::Snapshot(Box::new(snapshot)),
            )
            .expect("delivered");
        settled(scenario);
    };
    deliver(
        &mut scenario,
        &parent,
        snapshot(vec![user("Hello"), answer("Hi.")]),
    );
    scenario.key("esc");
    scenario.key("alt+g");
    settled(&mut scenario);
    let generation_of = |scenario: &Shown| {
        scenario
            .surface()
            .review()
            .and_then(|review| review.guide())
            .filter(|guide| matches!(guide.guide.scope, GuideScope::Stack { .. }))
            .and_then(|guide| {
                Some((
                    guide.guide.guide_id.clone(),
                    guide.version.version,
                    guide.version.generation.clone()?,
                ))
            })
    };
    let synthesis_asks = |host: &crate::testing::harness::ScriptedHost| {
        host.turns()
            .iter()
            .filter(|(session, request)| {
                *session == parent && request.text.contains("layer guides")
            })
            .map(|(_, request)| request.text.clone())
            .collect::<Vec<_>>()
    };
    let until = |scenario: &mut Shown, what: &str, done: &dyn Fn(&Shown) -> bool| {
        for _ in 0..30 {
            if done(scenario) {
                return;
            }
            settled(scenario);
        }
        assert!(done(scenario), "{what}: {}", scenario.frame().text());
    };

    scenario.key("f");
    until(&mut scenario, "every layer's child runs", &|scenario| {
        generation_of(scenario).is_some_and(|(_, _, generation)| {
            generation
                .areas
                .iter()
                .all(|area| area.status == GuideAreaStatus::Running)
        })
    });
    let (stack_id, first_version, generation) = generation_of(&scenario).expect("fan-out");
    let repo = fixture.root().to_path_buf();
    // Each child writes its layer guide; the live view never sees a turn end.
    for area in &generation.areas {
        let child = area.session_id.clone().expect("child");
        let layer_guide = area.guide_id.clone().expect("layer guide");
        assert!(write_in(
            &backend,
            &repo,
            &child,
            &layer_guide,
            &serde_json::json!([
                {"op": "put_section", "id": "s1", "kind": "purpose", "title": "Purpose", "body": "What it adds."},
                {"op": "set_status", "status": "complete"}
            ]),
        ));
    }
    scenario
        .surface_mut()
        .review_mut()
        .expect("review")
        .set_fan_out_reconcile_every(Some(std::time::Duration::ZERO));
    until(
        &mut scenario,
        "synthesis is asked from durable state",
        &|_| !synthesis_asks(&host).is_empty(),
    );
    let synthesis = synthesis_asks(&host).remove(0);
    for area in &generation.areas {
        let layer_guide = area.guide_id.clone().expect("layer guide");
        assert!(
            synthesis.contains(&format!("\"{layer_guide}\"")),
            "{synthesis}"
        );
    }
    assert!(synthesis.contains("\"guide_ids\""), "{synthesis}");
    let mut items = vec![user("Hello"), answer("Hi."), user(&synthesis)];
    let mut running = snapshot(items.clone());
    running.runtime.active_turn_id = Some("turn-synthesis".to_owned());
    deliver(&mut scenario, &parent, running);
    items.push(answer("Synthesized."));
    deliver(&mut scenario, &parent, snapshot(items.clone()));
    until(&mut scenario, "the first fan-out ends", &|scenario| {
        scenario
            .surface()
            .review()
            .is_some_and(|review| !review.fan_out_running())
    });

    // Nothing changed: a second walkthrough links every layer guide as it is.
    let children = host.child_sessions().len();
    scenario.key("esc");
    settled(&mut scenario);
    for _ in 0..3 {
        let screen = settled(&mut scenario);
        if screen
            .row_text(screen.height() - 1)
            .contains("next citation")
        {
            break;
        }
        scenario.key("alt+g");
    }
    scenario.key("f");
    until(
        &mut scenario,
        "a new version reuses every layer",
        &|scenario| {
            generation_of(scenario).is_some_and(|(_, version, generation)| {
                version > first_version && generation.areas.iter().all(|area| area.reused)
            })
        },
    );
    let (again, _, reused) = generation_of(&scenario).expect("second fan-out");
    assert_eq!(again, stack_id);
    assert_eq!(
        reused
            .areas
            .iter()
            .map(|area| area.guide_id.clone())
            .collect::<Vec<_>>(),
        generation
            .areas
            .iter()
            .map(|area| area.guide_id.clone())
            .collect::<Vec<_>>(),
        "the same layer guides"
    );
    until(&mut scenario, "synthesis is asked again", &|_| {
        synthesis_asks(&host).len() == 2
    });
    assert_eq!(
        host.child_sessions().len(),
        children,
        "no child was started"
    );
    let screen = scenario.frame();
    assert!(screen.contains("reused"), "{}", screen.text());
}
