//! Background-job list of a session, and the question before one is stopped.

use super::regions::PageRegion;
use super::semantic_dom_id;
use super::theme::{color, radius, space, surface, typeface};
use crate::context::{PresentationAction, PresentationContext};
use bcode_session_models::{BackgroundJob, SessionId};
use bcode_session_view_models::SessionViewSnapshot;
use hyperchad::template::{Containers, container};

/// State, run time and output size of a job on one line. A running job has none of the last two:
/// the page is not refreshed while only they change.
fn facts(job: &BackgroundJob) -> String {
    let mut facts = vec![job.state_text()];
    if !job.is_running() {
        facts.extend(
            job.runtime_text()
                .map(|runtime| format!("ran for {runtime}")),
        );
        facts.push(format!("{} bytes of output", job.output_bytes));
    }
    facts.extend(job.error.clone());
    facts.join(" · ")
}

/// The session's jobs, with a stop control for each that runs; nothing without jobs.
pub(super) fn background_jobs_section(
    snapshot: &SessionViewSnapshot,
    context: &impl PresentationContext,
) -> Containers {
    let Some((session_id, list)) = snapshot
        .session_id
        .zip(snapshot.runtime.background_jobs.as_ref())
        .filter(|(_, list)| !list.jobs.is_empty() || !list.unavailable_plugins.is_empty())
    else {
        return Vec::new();
    };
    container! {
        section #background-jobs background=(surface::PANEL) border=((1, surface::BORDER)) border-radius=((radius::PANEL)) padding=((space::LG)) margin-bottom=((space::S18)) {
            h2 color=(color::STRONG) font-size=((typeface::SECTION)) margin-bottom=((space::S14)) { "background jobs" }
            @for job in &list.jobs {
                @let item_id = semantic_dom_id("background-job", &format!("{}/{}", job.job.plugin_id, job.job.job_id));
                div id=(item_id) background=(surface::APP) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) padding=((space::S10)) margin-bottom=((space::SM)) {
                    div color=(color::STRONG) { (job.command.as_str()) }
                    div color=(color::MUTED) font-size=((typeface::DETAIL)) margin-top=((space::S3)) { (facts(job)) }
                    @if job.can_stop() {
                        form hx-post=(context.action_target(PresentationAction::StopBackgroundJob)) hx-target="#bcode-web-shell" hx-swap=this margin-top=((space::XS)) {
                            input type=hidden name="session_id" value=(session_id.to_string());
                            input type=hidden name="plugin_id" value=(job.job.plugin_id.as_str());
                            input type=hidden name="job_id" value=(job.job.job_id.as_str());
                            button type=submit { "Stop…" }
                        }
                    }
                }
            }
            @if list.more {
                div color=(color::MUTED) font-size=((typeface::DETAIL)) { "Older jobs are not shown." }
            }
            @for plugin_id in &list.unavailable_plugins {
                div color=(color::MUTED) font-size=((typeface::DETAIL)) { "Jobs of " (plugin_id.as_str()) " could not be read." }
            }
        }
    }
}

/// Render the region that asks before `job` is stopped. The answer posts the same action, confirmed
/// or dismissed.
#[must_use]
pub fn stop_background_job_question(
    session_id: SessionId,
    job: &BackgroundJob,
    context: &impl PresentationContext,
) -> Containers {
    let answers = [
        ("confirmed", "Stop the job"),
        ("dismiss", "Back without stopping"),
    ];
    let question = container! {
        section background=(surface::PANEL) border=((1, surface::BORDER)) border-radius=((radius::PANEL)) padding=((space::LG)) margin-bottom=((space::S18)) {
            h2 color=(color::STRONG) font-size=((typeface::SECTION)) { "Stop this background job?" }
            div white-space="preserve-wrap" { (job.command.as_str()) }
            div color=(color::MUTED) { (facts(job)) }
            div { "The agent is told that you stopped it." }
            @for (answer, label) in answers {
                form hx-post=(context.action_target(PresentationAction::StopBackgroundJob)) hx-target="#bcode-web-shell" hx-swap=this margin-top=((space::XS)) {
                    input type=hidden name="session_id" value=(session_id.to_string());
                    input type=hidden name="plugin_id" value=(job.job.plugin_id.as_str());
                    input type=hidden name="job_id" value=(job.job.job_id.as_str());
                    input type=hidden name=(answer) value="true";
                    button type=submit { (label) }
                }
            }
        }
    };
    PageRegion::StopJobQuestion.wrap(Some(session_id), question)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::tests::GuardedTestContext;
    use bcode_session_models::{BackgroundJobList, BackgroundJobRef, BackgroundJobState};

    fn job(id: &str, state: BackgroundJobState) -> BackgroundJob {
        BackgroundJob {
            job: BackgroundJobRef {
                plugin_id: "bcode.shell".to_owned(),
                job_id: id.to_owned(),
            },
            command: format!("make {id}"),
            state,
            holds_turn: true,
            started_at_ms: 1,
            runtime_ms: Some(65_000),
            exit_code: (state == BackgroundJobState::Exited).then_some(2),
            signal: None,
            stop_cause: None,
            remaining_processes: 0,
            error: None,
            output_bytes: 7,
            output_truncated: false,
        }
    }

    fn rendered(list: Option<BackgroundJobList>) -> String {
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(SessionId::new());
        snapshot.runtime.background_jobs = list;
        format!(
            "{:?}",
            background_jobs_section(&snapshot, &GuardedTestContext)
        )
    }

    #[test]
    fn lists_jobs_and_offers_to_stop_only_running_ones() {
        assert_eq!(rendered(None), "[]");
        assert_eq!(rendered(Some(BackgroundJobList::default())), "[]");
        let running = rendered(Some(BackgroundJobList {
            jobs: vec![job("up", BackgroundJobState::Running)],
            ..BackgroundJobList::default()
        }));
        assert!(running.contains("make up"));
        assert!(running.contains("/actions/stop-background-job?test-capability=opaque"));
        let ended = rendered(Some(BackgroundJobList {
            jobs: vec![job("done", BackgroundJobState::Exited)],
            more: true,
            unavailable_plugins: vec!["other.plugin".to_owned()],
        }));
        assert!(ended.contains("exited 2 · ran for 1m 05s · 7 bytes of output"));
        assert!(!ended.contains("/actions/stop-background-job"));
        assert!(ended.contains("Older jobs are not shown."));
        assert!(ended.contains("other.plugin"));
    }

    #[test]
    fn live_updates_replace_the_jobs_and_leave_the_question_alone() {
        let mut snapshot = SessionViewSnapshot::empty();
        let session_id = SessionId::new();
        snapshot.session_id = Some(session_id);
        let regions = |snapshot: &SessionViewSnapshot| {
            crate::pages::home::live_regions(snapshot, &[], &GuardedTestContext)
        };
        let jobs = PageRegion::BackgroundJobs.id(Some(session_id));
        let shown = |snapshot: &SessionViewSnapshot| {
            regions(snapshot)
                .into_iter()
                .find(|region| region.str_id.as_ref() == Some(&jobs))
                .map(|region| format!("{region:?}"))
                .expect("the region is there with and without jobs")
        };
        assert!(!shown(&snapshot).contains("make up"));
        snapshot.runtime.background_jobs = Some(BackgroundJobList {
            jobs: vec![job("up", BackgroundJobState::Running)],
            ..BackgroundJobList::default()
        });
        assert!(shown(&snapshot).contains("make up"));

        let question = PageRegion::StopJobQuestion.id(Some(session_id));
        assert!(!format!("{:?}", regions(&snapshot)).contains(&question));
        let page = crate::pages::home::home(&snapshot, &[], &GuardedTestContext);
        for id in [jobs, question] {
            assert!(format!("{page:?}").contains(&format!("{id:?}")), "{id}");
        }
    }

    #[test]
    fn the_question_names_the_job_and_only_its_answer_is_confirmed() {
        let job = job("up", BackgroundJobState::Running);
        let question = format!(
            "{:?}",
            stop_background_job_question(SessionId::new(), &job, &GuardedTestContext)
        );
        assert!(question.contains("make up"));
        assert!(question.contains("confirmed"));
        assert!(question.contains("dismiss"));
        let list = rendered(Some(BackgroundJobList {
            jobs: vec![job],
            ..BackgroundJobList::default()
        }));
        assert!(!list.contains("confirmed"));
    }
}
