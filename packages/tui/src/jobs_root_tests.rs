use super::{paint_focused_owner_for_root_test, root_test_model_with_history};
use crate::activity::ActivityState;
use crate::effects::{ScheduledEffect, TuiEffect, TuiEffectResult};
use crate::foreground::Foreground;
use crate::jobs_dialog::{JobsRequest, JobsSnapshot, NamedJob, STATUS_HIT_ID};
use crate::root_program::{BcodeRuntimeMessage, BcodeRuntimeModel, RootTimer};
use bcode_session_models::{
    BackgroundJob, BackgroundJobList, BackgroundJobOutput, BackgroundJobRef, BackgroundJobState,
    BackgroundJobStop, BackgroundJobStopCause, SessionId, background_jobs_text,
};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::{geometry::Rect, terminal::Terminal};

fn running_job() -> BackgroundJob {
    BackgroundJob {
        job: BackgroundJobRef {
            plugin_id: "bcode.shell".into(),
            job_id: "job-1".into(),
        },
        command: "cargo build".into(),
        state: BackgroundJobState::Running,
        holds_turn: true,
        started_at_ms: 1,
        runtime_ms: Some(1_000),
        exit_code: None,
        signal: None,
        stop_cause: None,
        remaining_processes: 0,
        error: None,
        output_bytes: 0,
        output_truncated: false,
    }
}

fn route(route: &str) -> crate::chat_loop::CommandDispatchRequest {
    crate::chat_loop::CommandDispatchRequest {
        action: bcode_command::CommandAction::Host {
            route: route.into(),
        },
        session: bcode_command::CommandSessionRequirement::Optional,
    }
}

fn key(model: &mut BcodeRuntimeModel, key: KeyCode) {
    let _invalidation = model.handle_basic_terminal_event(Event::Key(KeyStroke::simple(key)));
}

fn effects(model: &mut BcodeRuntimeModel) -> Vec<TuiEffect> {
    let (effects, _) = model.chat.pending_effects.drain_runtime();
    effects
        .into_iter()
        .map(|ScheduledEffect { effect, .. }| effect)
        .collect()
}

/// Fire the view's timer and return the read it starts.
fn poll(model: &mut BcodeRuntimeModel) -> Option<JobsRequest> {
    let _damage = model.handle_timer(&RootTimer::JobsPoll.id());
    effects(model).into_iter().find_map(|effect| match effect {
        TuiEffect::LoadBackgroundJobs { request } => Some(request),
        _ => None,
    })
}

fn complete(model: &mut BcodeRuntimeModel, result: TuiEffectResult) {
    bmux_tui_runtime::Program::update(
        model,
        bmux_tui_runtime::RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(Box::new(
            result,
        ))),
    )
    .expect("completed effect");
}

fn answer(model: &mut BcodeRuntimeModel, request: JobsRequest, text: &str) {
    let job = running_job();
    let output = request.read.is_some().then(|| {
        Ok(BackgroundJobOutput {
            job: job.clone(),
            offset: 0,
            next_offset: text.len() as u64,
            text: text.into(),
        })
    });
    let list = BackgroundJobList {
        jobs: vec![job],
        ..BackgroundJobList::default()
    };
    complete(
        model,
        TuiEffectResult::BackgroundJobsLoaded {
            request,
            result: Ok(JobsSnapshot { list, output }),
        },
    );
}

fn paint(model: &mut BcodeRuntimeModel) -> String {
    let mut bytes = Vec::new();
    let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 100, 30));
    paint_focused_owner_for_root_test(model, &mut terminal);
    drop(terminal);
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn a_job_is_followed_and_stopped_while_the_turn_goes_on() {
    let session_id = SessionId::new();
    let mut model = root_test_model_with_history(session_id, &[]);
    model.apply_root_command_action(route("jobs.open"));
    assert_eq!(model.loop_state.foreground(), Some(Foreground::Jobs));
    let list = poll(&mut model).expect("the list is read at once");
    assert_eq!(list.session_id, session_id);
    assert!(poll(&mut model).is_none(), "one read at a time");
    answer(&mut model, list, "");
    let log = poll(&mut model).expect("then the log");
    answer(&mut model, log, "Compiling\n");
    assert!(paint(&mut model).contains("Compiling"));

    key(&mut model, KeyCode::Char('s'));
    assert!(effects(&mut model).is_empty(), "it asks first");
    key(&mut model, KeyCode::Enter);
    assert!(matches!(
        effects(&mut model).as_slice(),
        [TuiEffect::StopBackgroundJob { session_id: target, job }]
            if *target == session_id && *job == NamedJob::from(&running_job())
    ));

    // Closing the view does not take the request back, and the user still learns of its end.
    key(&mut model, KeyCode::Escape);
    assert_eq!(model.loop_state.foreground(), None);
    assert!(poll(&mut model).is_none(), "a closed view reads nothing");
    let mut job = running_job();
    job.state = BackgroundJobState::Exited;
    job.stop_cause = Some(BackgroundJobStopCause::User);
    complete(
        &mut model,
        TuiEffectResult::BackgroundJobStopped {
            session_id,
            job: NamedJob::from(&running_job()),
            result: Ok(BackgroundJobStop { job, stopped: true }),
        },
    );
    let status = model.chat.app.status();
    assert!(status.contains("Stopped") && status.contains("cargo build"));
    drop(model);
}

#[tokio::test]
async fn the_status_text_of_a_waiting_turn_opens_the_jobs() {
    let mut model = root_test_model_with_history(SessionId::new(), &[]);
    let hit = |model: &BcodeRuntimeModel| {
        model
            .committed_hits
            .regions()
            .iter()
            .find(|hit| hit.id.as_str() == STATUS_HIT_ID)
            .map(|hit| hit.area)
    };
    model
        .chat
        .app
        .set_activity_for_test(ActivityState::RuntimeWork {
            detail: "running tool".into(),
        });
    paint(&mut model);
    assert_eq!(hit(&model), None);

    model
        .chat
        .app
        .set_activity_for_test(ActivityState::RuntimeWork {
            detail: format!(
                "{}{}…",
                bcode_session_models::TURN_WAITING_PREFIX,
                background_jobs_text(2)
            ),
        });
    assert!(paint(&mut model).contains("2 background jobs"));
    let area = hit(&model).expect("the status text is a target");
    let press = MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        bmux_tui::geometry::Point::new(area.x + 4, area.y),
    );
    let _damage = model.handle_basic_terminal_event(Event::Mouse(press));
    assert_eq!(model.loop_state.foreground(), Some(Foreground::Jobs));
    paint(&mut model);
    assert_eq!(hit(&model), None, "the view covers it");
    drop(model);
}

/// Starts `effects` at once in the runtime and collects their results.
struct EffectRun {
    effects: Vec<ScheduledEffect>,
    client: bcode_client::BcodeClient,
    expected: usize,
    results: Vec<TuiEffectResult>,
}

impl bmux_tui_runtime::Program for EffectRun {
    type Message = BcodeRuntimeMessage;
    type Error = std::convert::Infallible;

    fn update(
        &mut self,
        event: bmux_tui_runtime::RuntimeEvent<Self::Message>,
    ) -> Result<bmux_tui_runtime::Update<Self::Message>, Self::Error> {
        let mut update = bmux_tui_runtime::Update::none();
        match event {
            bmux_tui_runtime::RuntimeEvent::Message(BcodeRuntimeMessage::Bootstrap { handle }) => {
                for ScheduledEffect { effect, schedule, .. } in std::mem::take(&mut self.effects) {
                    update = update.with_command(effect.command_with_responsibility(
                        schedule,
                        None,
                        Some(&self.client),
                        Some(&self.client),
                        crate::effects::ManagedEffectAccess::default(),
                        handle.clone(),
                    ));
                }
            }
            bmux_tui_runtime::RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
                result,
            )) => {
                self.results.push(*result);
                if self.results.len() == self.expected {
                    return Ok(bmux_tui_runtime::Update::exit());
                }
            }
            _ => {}
        }
        Ok(update)
    }
}

#[cfg(unix)]
#[tokio::test]
async fn stops_of_two_jobs_overlap_and_both_are_answered() {
    let session_id = SessionId::new();
    let mut model = root_test_model_with_history(session_id, &[]);
    model.apply_root_command_action(route("jobs.open"));
    let request = poll(&mut model).expect("the list is read at once");
    let mut second = running_job();
    second.job.job_id = "job-2".into();
    second.command = "make docs".into();
    complete(
        &mut model,
        TuiEffectResult::BackgroundJobsLoaded {
            request,
            result: Ok(JobsSnapshot {
                list: BackgroundJobList {
                    jobs: vec![running_job(), second],
                    ..BackgroundJobList::default()
                },
                output: None,
            }),
        },
    );
    model.chat.pending_effects.drain_runtime();
    for pressed in [
        KeyCode::Char('s'),
        KeyCode::Enter,
        KeyCode::Down,
        KeyCode::Char('s'),
        KeyCode::Enter,
    ] {
        key(&mut model, pressed);
    }
    let (effects, _) = model.chat.pending_effects.drain_runtime();
    drop(model);
    assert_eq!(effects.len(), 2);

    // Nobody answers here, so each stop fails; none may be passed over.
    let directory = tempfile::tempdir().expect("socket directory");
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.path().join("missing.sock"));
    let (runtime, handle) = bmux_tui_runtime::Runtime::new(
        EffectRun {
            effects,
            client: bcode_client::BcodeClient::new(endpoint),
            expected: 2,
            results: Vec::new(),
        },
        bmux_tui_runtime::HeadlessPresenter::default(),
        bmux_tui_runtime::RuntimeConfig::default(),
    );
    assert!(
        handle
            .try_send(BcodeRuntimeMessage::Bootstrap {
                handle: handle.clone(),
            })
            .is_ok()
    );
    let (rejected, results) =
        tokio::time::timeout(std::time::Duration::from_secs(20), runtime.run())
            .await
            .expect("both stops are answered")
            .map_or_else(
                |_| panic!("runtime failed"),
                |run| (run.stats.commands_rejected, run.program.results),
            );
    assert_eq!(rejected, 0);
    let mut answered = results
        .iter()
        .map(|result| match result {
            TuiEffectResult::BackgroundJobStopped { job, result, .. } => {
                assert!(result.is_err());
                job.command.as_str()
            }
            _ => panic!("only stops were started"),
        })
        .collect::<Vec<_>>();
    answered.sort_unstable();
    assert_eq!(answered, ["cargo build", "make docs"]);
}
