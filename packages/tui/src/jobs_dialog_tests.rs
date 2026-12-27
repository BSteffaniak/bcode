//! Behaviour of the background jobs view against requests, keys, clicks and painted frames.

use super::*;
use crate::jobs_dialog_render::render_jobs_dialog;
use crate::keymap::BmuxKeyMap;
use crate::render::TuiTheme;
use bcode_session_models::{BackgroundJobState, BackgroundJobStopCause};
use bmux_keyboard::KeyCode;
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Point;
use bmux_tui::hit::HitMap;
use bmux_tui::paint::PaintCx;

fn reference(id: &str) -> BackgroundJobRef {
    BackgroundJobRef {
        plugin_id: "bcode.shell".to_owned(),
        job_id: id.to_owned(),
    }
}

fn job(id: &str, state: BackgroundJobState, output_bytes: u64) -> BackgroundJob {
    BackgroundJob {
        job: reference(id),
        command: format!("make {id} 建物 👩‍💻 e\u{301}"),
        state,
        holds_turn: true,
        started_at_ms: 1,
        runtime_ms: Some(187_000),
        exit_code: (state == BackgroundJobState::Exited).then_some(3),
        signal: None,
        stop_cause: None,
        remaining_processes: 0,
        error: None,
        output_bytes,
        output_truncated: false,
    }
}

fn named(id: &str) -> NamedJob {
    NamedJob::from(&job(id, RUNNING, 0))
}

const RUNNING: BackgroundJobState = BackgroundJobState::Running;

fn list(jobs: &[BackgroundJob]) -> BackgroundJobList {
    BackgroundJobList {
        jobs: jobs.to_vec(),
        ..BackgroundJobList::default()
    }
}

fn output(job: &BackgroundJob, offset: u64, text: &str) -> BackgroundJobOutput {
    BackgroundJobOutput {
        job: job.clone(),
        offset,
        next_offset: offset + text.len() as u64,
        text: text.to_owned(),
    }
}

fn keymap() -> BmuxKeyMap {
    BmuxKeyMap::from_config(&bcode_config::TuiConfig::default())
}

fn press(dialog: &mut JobsDialogState, key: KeyCode) -> JobsOutcome {
    dialog.handle_key(KeyStroke::simple(key), &keymap(), Instant::now())
}

/// Answer the next request with `jobs` and, when a log is asked for, `text` at `offset`.
fn answer(dialog: &mut JobsDialogState, jobs: &[BackgroundJob], offset: u64, text: &str) {
    let request = dialog.begin_request();
    let output = request.read.as_ref().map(|(wanted, _)| {
        let job = jobs.iter().find(|job| job.job == *wanted).unwrap();
        Ok(output(job, offset, text))
    });
    assert!(dialog.accept(
        &request,
        Ok(JobsSnapshot {
            list: list(jobs),
            output
        }),
        Instant::now()
    ));
}

/// A view of `jobs` whose first job's log is `text`.
fn opened(jobs: &[BackgroundJob], text: &str) -> JobsDialogState {
    let mut dialog = JobsDialogState::new(SessionId::new(), Instant::now());
    answer(&mut dialog, jobs, 0, "");
    answer(&mut dialog, jobs, 0, text);
    dialog
}

fn paint(dialog: &mut JobsDialogState, width: u16, height: u16) -> (String, HitMap) {
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    render_jobs_dialog(
        dialog,
        &mut PaintCx::new(&mut frame),
        &TuiTheme::for_theme_id("terminal-native"),
        &keymap(),
    );
    let hits = frame.hits().clone();
    let mut text = String::new();
    for y in 0..height {
        for x in 0..width {
            if let Some(cell) = frame.buffer().get(Point::new(x, y))
                && !cell.is_wide_continuation()
            {
                text.push_str(&cell.symbol);
            }
        }
        text.push('\n');
    }
    (text, hits)
}

fn log_text(dialog: &JobsDialogState) -> String {
    dialog
        .log()
        .map_or_else(String::new, |log| log.text.clone())
}

#[test]
fn shows_command_state_run_time_exit_code_and_log() {
    let jobs = [
        job("one", RUNNING, 12),
        job("two", BackgroundJobState::Exited, 0),
    ];
    let mut dialog = opened(&jobs, "step 1\nstep 2\n");
    let (text, _) = paint(&mut dialog, 100, 24);
    for part in [
        "› running",
        "3m 07s",
        "make one 建物 👩‍💻 e\u{301}",
        "exited 3",
        "make two",
        "step 1",
        "step 2",
        "following",
        "Stop s",
        "Let turn end l",
    ] {
        assert!(text.contains(part), "{part:?} is missing in\n{text}");
    }
}

#[test]
fn says_that_there_are_no_jobs_once_that_is_known() {
    let mut dialog = JobsDialogState::new(SessionId::new(), Instant::now());
    assert!(paint(&mut dialog, 80, 20).0.contains("Loading…"));
    answer(&mut dialog, &[], 0, "");
    let (text, _) = paint(&mut dialog, 80, 20);
    assert!(text.contains("no background jobs"), "{text}");
    assert_eq!(press(&mut dialog, KeyCode::Char('s')), JobsOutcome::Handled);
    assert!(dialog.question().is_none());
}

#[test]
fn stays_inside_every_area_and_its_hit_regions_match_what_is_painted() {
    let jobs = (0..20)
        .map(|index| job(&format!("job-{index}"), RUNNING, 500))
        .collect::<Vec<_>>();
    let mut dialog = opened(&jobs, &"建物 👩‍💻 e\u{301}\tlong line of output ".repeat(40));
    for _ in 0..12 {
        press(&mut dialog, KeyCode::Down);
    }
    let selected = dialog.selected().unwrap().job.clone();
    answer(&mut dialog, &jobs, 0, "again\n");
    for question in [false, true] {
        if question {
            press(&mut dialog, KeyCode::Char('s'));
        }
        for (width, height) in [
            (120, 40),
            (0, 0),
            (1, 1),
            (2, 3),
            (5, 40),
            (12, 8),
            (45, 6),
            (120, 4),
            (120, 40),
        ] {
            let area = Rect::new(0, 0, width, height);
            let (text, hits) = paint(&mut dialog, width, height);
            for hit in hits.regions() {
                assert_eq!(hit.area.intersection(area), hit.area, "{width}x{height}");
            }
            assert_eq!(dialog.selected().unwrap().job, selected);
            if (width, height) == (120, 40) {
                let row = hits
                    .regions()
                    .iter()
                    .find(|hit| hit.id.as_str() == row_hit_id(&selected))
                    .expect("the selected job is visible");
                let line = text.lines().nth(usize::from(row.area.y)).unwrap();
                assert!(line.contains("› running"), "{line}");
                assert!(
                    line.contains(&format!("make {}", selected.job_id)),
                    "{line}"
                );
            }
        }
    }
}

#[test]
fn a_click_selects_the_job_painted_there() {
    let jobs = [job("one", RUNNING, 0), job("two", RUNNING, 0)];
    let mut dialog = opened(&jobs, "");
    let (_, hits) = paint(&mut dialog, 100, 24);
    let hit = hits
        .regions()
        .iter()
        .find(|hit| hit.id.as_str() == row_hit_id(&reference("two")))
        .unwrap();
    assert_eq!(
        dialog.handle_click(hit.id.as_str(), Instant::now()),
        JobsOutcome::Handled
    );
    assert_eq!(dialog.selected().unwrap().job, reference("two"));
    assert!(dialog.log().is_none(), "the other job's log is gone");
    assert_eq!(
        dialog.handle_click("composer", Instant::now()),
        JobsOutcome::Ignored
    );
}

#[test]
fn follows_the_log_from_where_it_read_to() {
    let mut running = job("one", RUNNING, 6);
    let mut dialog = opened(std::slice::from_ref(&running), "first\n");
    running.output_bytes = 13;
    let request = dialog.begin_request();
    assert_eq!(request.read, Some((reference("one"), Some(6))));
    assert!(dialog.accept(
        &request,
        Ok(JobsSnapshot {
            list: list(std::slice::from_ref(&running)),
            output: Some(Ok(output(&running, 6, "second\n"))),
        }),
        Instant::now()
    ));
    assert_eq!(log_text(&dialog), "first\nsecond\n");

    let mut ended = running;
    ended.state = BackgroundJobState::Exited;
    answer(&mut dialog, std::slice::from_ref(&ended), 13, "");
    assert_eq!(log_text(&dialog), "first\nsecond\n");
    assert_eq!(dialog.begin_request().read, None, "a whole log is not read");
}

#[test]
fn a_flood_of_output_keeps_a_bounded_tail() {
    let mut running = job("one", RUNNING, 0);
    let mut dialog = opened(std::slice::from_ref(&running), "");
    let part = "建物 line\n".repeat(READ_BYTES as usize / 16);
    let mut offset = 0;
    for _ in 0..8 {
        running.output_bytes = offset + part.len() as u64;
        answer(&mut dialog, std::slice::from_ref(&running), offset, &part);
        offset += part.len() as u64;
        assert!(log_text(&dialog).len() <= MAX_LOG_BYTES);
    }
    assert!(dialog.log().unwrap().omits_start());
    assert!(log_text(&dialog).starts_with("建物 line\n"), "whole lines");

    // One endless line is cut on a character.
    let line = "建".repeat(READ_BYTES as usize / 3);
    for _ in 0..4 {
        running.output_bytes = offset + line.len() as u64;
        answer(&mut dialog, std::slice::from_ref(&running), offset, &line);
        offset += line.len() as u64;
        assert!(log_text(&dialog).len() <= MAX_LOG_BYTES);
    }

    // So it is when its end was already written.
    let line = "建".repeat(READ_BYTES as usize / 3 - 1) + "\n";
    for ending in ["", "\n\n"] {
        let mut dialog = opened(std::slice::from_ref(&running), "");
        let mut offset = 0;
        for part in [line.trim_end(), line.trim_end(), &(line.clone() + ending)] {
            answer(&mut dialog, std::slice::from_ref(&running), offset, part);
            offset += part.len() as u64;
        }
        let shown = &dialog.log().unwrap().lines()[0];
        assert!(shown.width() > READ_BYTES as usize / 3, "the line shows");
    }

    // Far behind, it goes on at the end instead of reading everything in between.
    running.output_bytes = offset + 10 * MAX_LOG_BYTES as u64;
    answer(&mut dialog, std::slice::from_ref(&running), offset, "x");
    assert_eq!(dialog.begin_request().read, Some((reference("one"), None)));
}

#[test]
fn reading_back_holds_the_log_until_the_user_returns_to_its_end() {
    let text = "line\n".repeat(READ_BYTES as usize / 5);
    let bytes = text.len() as u64;
    let running = job("one", RUNNING, 4 * bytes);
    let jobs = std::slice::from_ref(&running);
    let mut dialog = opened(jobs, &text);
    answer(&mut dialog, jobs, bytes, &text);
    paint(&mut dialog, 100, 24);
    press(&mut dialog, KeyCode::PageUp);
    let offset = dialog.scroll().get().vertical_offset();
    assert!(!dialog.scroll().get().follows_bottom());
    assert_eq!(dialog.begin_request().read, None);
    let (painted, _) = paint(&mut dialog, 100, 24);
    assert!(painted.contains("The log waits while you read back"));
    assert_eq!(dialog.scroll().get().vertical_offset(), offset);

    press(&mut dialog, KeyCode::End);
    assert!(dialog.begin_request().read.is_some());

    // The wheel scrolls the painted log.
    paint(&mut dialog, 100, 24);
    let area = dialog.painted.as_ref().unwrap().area;
    let up = MouseEvent::new(MouseEventKind::ScrollUp, Point::new(area.x, area.y));
    assert!(dialog.handle_log_mouse(&Event::Mouse(up), Instant::now()));
    assert!(!dialog.scroll().get().follows_bottom());
    let outside = MouseEvent::new(MouseEventKind::ScrollUp, Point::new(0, 0));
    assert!(!dialog.handle_log_mouse(&Event::Mouse(outside), Instant::now()));
}

#[test]
fn a_job_stops_only_after_the_question() {
    let running = job("one", RUNNING, 0);
    let jobs = [running.clone(), job("two", RUNNING, 0)];
    let mut dialog = opened(&jobs, "");
    assert_eq!(press(&mut dialog, KeyCode::Enter), JobsOutcome::Ignored);
    assert_eq!(press(&mut dialog, KeyCode::Char('s')), JobsOutcome::Handled);
    let (text, hits) = paint(&mut dialog, 100, 24);
    assert!(text.contains("Stop this job? make one"), "{text}");
    let has = |id: &str| hits.regions().iter().any(|hit| hit.id.as_str() == id);
    assert!(has("jobs.actions.tui.control.submit"));
    assert!(!has("jobs.actions.tui.jobs.stop"));
    // The question keeps its job.
    press(&mut dialog, KeyCode::Down);
    assert_eq!(dialog.question().unwrap().job, reference("one"));
    assert_eq!(press(&mut dialog, KeyCode::Escape), JobsOutcome::Handled);
    assert!(dialog.question().is_none());

    press(&mut dialog, KeyCode::Char('s'));
    assert_eq!(
        dialog.handle_click("jobs.actions.tui.control.submit", Instant::now()),
        JobsOutcome::Stop(named("one"))
    );
    let mut stopped = running;
    stopped.state = BackgroundJobState::Exited;
    stopped.exit_code = None;
    stopped.stop_cause = Some(BackgroundJobStopCause::User);
    let text = dialog.accept_stop(
        &named("one"),
        &Ok(BackgroundJobStop {
            job: stopped,
            stopped: true,
        }),
        Instant::now(),
    );
    assert!(text.contains("the agent is told that you did it: make one"));
    let (painted, _) = paint(&mut dialog, 100, 24);
    assert!(painted.contains("stopped by user"), "{painted}");
    assert!(painted.contains(&text), "{painted}");
}

#[test]
fn the_question_goes_away_when_the_job_ends_by_itself() {
    let mut dialog = opened(&[job("one", RUNNING, 0)], "");
    press(&mut dialog, KeyCode::Char('s'));
    answer(
        &mut dialog,
        &[job("one", BackgroundJobState::Exited, 0)],
        0,
        "",
    );
    assert!(dialog.question().is_none());
    assert_eq!(press(&mut dialog, KeyCode::Enter), JobsOutcome::Ignored);
    press(&mut dialog, KeyCode::Char('s'));
    assert!(dialog.question().is_none());
}

#[test]
fn only_a_job_that_holds_the_turn_can_be_left_running() {
    let mut beside = job("one", RUNNING, 0);
    let mut dialog = opened(std::slice::from_ref(&beside), "");
    assert_eq!(
        press(&mut dialog, KeyCode::Char('l')),
        JobsOutcome::Leave(named("one"))
    );
    beside.holds_turn = false;
    answer(&mut dialog, std::slice::from_ref(&beside), 0, "");
    assert_eq!(press(&mut dialog, KeyCode::Char('l')), JobsOutcome::Handled);
    let (text, _) = paint(&mut dialog, 100, 24);
    assert!(text.contains("does not wait for this job"), "{text}");
}

#[test]
fn late_answers_change_nothing() {
    let jobs = [job("one", RUNNING, 5), job("two", RUNNING, 5)];
    let mut dialog = opened(&jobs, "");
    let old = dialog.begin_request();
    press(&mut dialog, KeyCode::Down);
    let stale = |request: &JobsRequest, dialog: &mut JobsDialogState| {
        dialog.accept(
            request,
            Ok(JobsSnapshot {
                list: list(&[]),
                output: Some(Ok(output(&jobs[0], 0, "old"))),
            }),
            Instant::now(),
        )
    };
    assert!(!stale(&old, &mut dialog));
    assert_eq!(dialog.jobs().len(), 2);
    assert!(dialog.log().is_none());

    // A view opened later does not take the answers of the one before.
    let left = dialog.begin_request();
    let mut reopened = JobsDialogState::new(dialog.session_id(), Instant::now());
    let _current = reopened.begin_request();
    assert!(!stale(&left, &mut reopened));
    assert!(!reopened.is_loaded());
}

#[test]
fn a_failure_is_shown_and_tried_again() {
    let mut dialog = opened(&[job("one", RUNNING, 0)], "");
    let request = dialog.begin_request();
    let now = Instant::now();
    assert!(dialog.accept(&request, Err(ClientError::UnexpectedResponse), now));
    assert_eq!(dialog.next_poll_at(), Some(now + IDLE_INTERVAL));
    assert!(paint(&mut dialog, 100, 24).0.contains("Jobs unavailable"));
    assert_eq!(dialog.jobs().len(), 1, "what is known stays");
}

#[test]
fn stops_of_two_jobs_are_told_apart() {
    let jobs = [job("one", RUNNING, 0), job("two", RUNNING, 0)];
    let mut dialog = opened(&jobs, "");
    let stop = |dialog: &mut JobsDialogState| {
        press(dialog, KeyCode::Char('s'));
        press(dialog, KeyCode::Enter)
    };
    assert_eq!(stop(&mut dialog), JobsOutcome::Stop(named("one")));
    assert_eq!(
        dialog.notice().as_deref(),
        Some("Stopping: make one 建物 👩‍💻 e\u{301}")
    );
    // The same job is not asked for twice.
    assert_eq!(press(&mut dialog, KeyCode::Char('s')), JobsOutcome::Handled);
    assert!(dialog.question().is_none());
    assert!(dialog.notice().unwrap().contains("already being stopped"));
    press(&mut dialog, KeyCode::Down);
    assert_eq!(stop(&mut dialog), JobsOutcome::Stop(named("two")));
    assert_eq!(dialog.notice().as_deref(), Some("Stopping 2 jobs"));

    let mut first = jobs[0].clone();
    first.state = BackgroundJobState::Exited;
    first.stop_cause = Some(BackgroundJobStopCause::User);
    first.remaining_processes = 2;
    let text = dialog.accept_stop(
        &named("one"),
        &Ok(BackgroundJobStop {
            job: first.clone(),
            stopped: false,
        }),
        Instant::now(),
    );
    assert!(text.contains("2 processes still run"), "{text}");
    assert!(text.contains("make one"), "{text}");
    answer(&mut dialog, &[first, jobs[1].clone()], 0, "");
    assert!(dialog.notice().unwrap().starts_with("Stopping: make two"));
    let failed = dialog.accept_stop(
        &named("two"),
        &Err(ClientError::UnexpectedResponse),
        Instant::now(),
    );
    assert!(failed.starts_with("May still run: make two"), "{failed}");

    // What is left of an ended job can be stopped again.
    press(&mut dialog, KeyCode::Up);
    assert_eq!(stop(&mut dialog), JobsOutcome::Stop(named("one")));
    let text = |stop_cause| {
        let mut job = jobs[0].clone();
        job.state = BackgroundJobState::Exited;
        job.stop_cause = stop_cause;
        stop_text(&named("one"), &Ok(BackgroundJobStop { job, stopped: true }))
    };
    assert!(text(Some(BackgroundJobStopCause::User)).contains("the agent is told"));
    assert!(text(None).starts_with("Ended what still ran of it: make one"));
}
