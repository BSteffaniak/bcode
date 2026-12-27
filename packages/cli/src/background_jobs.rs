//! `bcode jobs`: list, follow and stop a session's background jobs.

use super::{CliError, print_json_line, write_json_result};
use bcode_client::{BcodeClient, ClientError};
use bcode_session_models::{
    BackgroundJob, BackgroundJobList, BackgroundJobOutput, BackgroundJobReadRequest,
    BackgroundJobRef, BackgroundJobStop, BackgroundJobStopCause, MAX_BACKGROUND_JOB_READ_BYTES,
    SessionId,
};
use clap::Subcommand;
use std::io::Write;
use std::time::Duration;

/// Pause between reads while a job prints nothing new.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(500);
/// Bytes of earlier output shown before following.
const FOLLOW_TAIL_BYTES: u32 = 4 * 1024;
/// Failed reads in a row after which following gives up. A daemon that restarts answers again
/// within a few.
const MAX_FOLLOW_FAILURES: u32 = 10;

/// Commands on background jobs.
#[derive(Debug, Subcommand)]
pub enum JobsCommand {
    /// List running and recently ended jobs.
    List {
        /// Session that owns the jobs.
        session_id: SessionId,
        /// Print the bounded list as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a job's output until it ends. Interrupting this does not stop the job.
    Follow {
        /// Session that owns the job.
        session_id: SessionId,
        /// Job identifier from `jobs list`.
        job_id: String,
        /// Start with the first output instead of the last 4 KiB.
        #[arg(long)]
        from_start: bool,
        /// Emit one JSON object per line: `background_job_output` records, then one
        /// `background_job_ended`.
        #[arg(long)]
        json: bool,
    },
    /// Stop a job. The agent is told that you did it. Fails when something of the job still runs.
    Stop {
        /// Session that owns the job.
        session_id: SessionId,
        /// Job identifier from `jobs list`.
        job_id: String,
        /// Print the job and whether this stopped it as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Let the session's turn end while a job runs on, as for a development server.
    LeaveRunning {
        /// Session that owns the job.
        session_id: SessionId,
        /// Job identifier from `jobs list`.
        job_id: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Run one `bcode jobs` command.
pub async fn run(command: JobsCommand) -> Result<(), CliError> {
    let client = BcodeClient::default_endpoint();
    match command {
        JobsCommand::List { session_id, json } => {
            let list = client.list_background_jobs(session_id).await?;
            write_list(&mut std::io::stdout().lock(), &list, json)
        }
        JobsCommand::Follow {
            session_id,
            job_id,
            from_start,
            json,
        } => {
            let job = find(&client, session_id, &job_id).await?;
            let read = async |offset: Option<u64>| {
                let request = BackgroundJobReadRequest {
                    session_id,
                    job: job.clone(),
                    offset,
                    max_bytes: if offset.is_some() {
                        MAX_BACKGROUND_JOB_READ_BYTES
                    } else {
                        FOLLOW_TAIL_BYTES
                    },
                };
                client.read_background_job(request).await
            };
            follow(read, from_start, |output| write_output(output, json)).await
        }
        JobsCommand::Stop {
            session_id,
            job_id,
            json,
        } => {
            let job = find(&client, session_id, &job_id).await?;
            let result = client.stop_background_job(session_id, job).await?;
            write_stop(&mut std::io::stdout().lock(), &result, json)
        }
        JobsCommand::LeaveRunning {
            session_id,
            job_id,
            json,
        } => {
            let job = find(&client, session_id, &job_id).await?;
            client
                .leave_background_job_running(session_id, job.clone())
                .await?;
            let mut output = std::io::stdout().lock();
            if json {
                return write_json_result(
                    &mut output,
                    &serde_json::json!({ "job": job, "left_running": true }),
                );
            }
            writeln!(output, "{job_id}: the turn no longer waits for it")?;
            Ok(())
        }
    }
}

/// The listed job named `job_id`. Two plugins may use one identifier; that is not guessed.
async fn find(
    client: &BcodeClient,
    session_id: SessionId,
    job_id: &str,
) -> Result<BackgroundJobRef, CliError> {
    let list = client.list_background_jobs(session_id).await?;
    named(&list, job_id).map_err(|message| {
        CliError::Client(ClientError::Server {
            code: "background_job_not_found".to_owned(),
            message,
        })
    })
}

fn named(list: &BackgroundJobList, job_id: &str) -> Result<BackgroundJobRef, String> {
    let mut jobs = list.jobs.iter().filter(|job| job.job.job_id == job_id);
    match (jobs.next(), jobs.next()) {
        (Some(job), None) => Ok(job.job.clone()),
        (Some(_), Some(_)) => Err(format!("more than one plugin has a job {job_id}")),
        (None, _) if list.more => Err(format!(
            "{job_id} is not among the listed jobs of this session; older ones are not listed"
        )),
        (None, _) => Err(format!("this session has no background job {job_id}")),
    }
}

/// Whether reading again may succeed: the daemon is away, perhaps restarting, or the job's plugin
/// did not answer in time. Any other answer of the daemon says that the job cannot be read.
fn may_answer_later(error: &ClientError) -> bool {
    match error {
        ClientError::Server { code, .. } => code == "background_job_unavailable",
        _ => true,
    }
}

/// Hand the output that `read` answers, from an offset or the end, to `write` until the job ended
/// and all of it was read.
async fn follow(
    read: impl AsyncFn(Option<u64>) -> Result<BackgroundJobOutput, ClientError>,
    from_start: bool,
    mut write: impl FnMut(&BackgroundJobOutput) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let mut offset = from_start.then_some(0);
    let mut failures = 0;
    loop {
        let output = match read(offset).await {
            Ok(output) => output,
            Err(error) => {
                failures += 1;
                if !may_answer_later(&error) || failures >= MAX_FOLLOW_FAILURES {
                    return Err(error.into());
                }
                tokio::time::sleep(FOLLOW_INTERVAL).await;
                continue;
            }
        };
        failures = 0;
        write(&output)?;
        if output.is_complete() {
            return Ok(());
        }
        // Read on at once while there is more; a held-back incomplete character is not more.
        let behind =
            output.next_offset > output.offset && output.next_offset < output.job.output_bytes;
        offset = Some(output.next_offset);
        if !behind {
            tokio::time::sleep(FOLLOW_INTERVAL).await;
        }
    }
}

fn write_output(output: &BackgroundJobOutput, json: bool) -> Result<(), CliError> {
    if json {
        if !output.text.is_empty() {
            print_json_line(&serde_json::json!({
                "type": "background_job_output",
                "offset": output.offset,
                "next_offset": output.next_offset,
                "text": output.text,
            }))?;
        }
        if output.is_complete() {
            print_json_line(&serde_json::json!({
                "type": "background_job_ended",
                "job": output.job,
            }))?;
        }
        return Ok(());
    }
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(output.text.as_bytes())?;
    stdout.flush()?;
    if output.is_complete() {
        // Not part of the output, so a pipe gets the output alone.
        eprintln!("{}", summary(&output.job));
    }
    Ok(())
}

/// State and run time of a job.
fn summary(job: &BackgroundJob) -> String {
    let mut text = format!("{}: {}", job.job.job_id, job.state_text());
    if let Some(runtime) = job.runtime_text() {
        text.push_str(" after ");
        text.push_str(&runtime);
    }
    if let Some(error) = &job.error {
        text.push_str(": ");
        text.push_str(error);
    }
    text
}

fn write_list(
    output: &mut impl Write,
    list: &BackgroundJobList,
    json: bool,
) -> Result<(), CliError> {
    if json {
        return write_json_result(output, list);
    }
    if list.jobs.is_empty() && list.unavailable_plugins.is_empty() {
        writeln!(output, "no background jobs")?;
    }
    for job in &list.jobs {
        writeln!(
            output,
            "{}\t{}\t{}\t{}",
            job.job.job_id,
            job.state_text(),
            job.runtime_text().as_deref().unwrap_or("-"),
            job.command
        )?;
    }
    if list.more {
        writeln!(output, "older jobs are not listed")?;
    }
    for plugin_id in &list.unavailable_plugins {
        writeln!(output, "jobs of {plugin_id} could not be read")?;
    }
    Ok(())
}

fn write_stop(
    output: &mut impl Write,
    result: &BackgroundJobStop,
    json: bool,
) -> Result<(), CliError> {
    if json {
        write_json_result(output, result)?;
    }
    // A script must not go on as if the job were gone.
    if result.job.can_stop() {
        return Err(CliError::BackgroundJobStillRuns(summary(&result.job)));
    }
    if json {
        return Ok(());
    }
    let note = if !result.stopped {
        " (it had already ended)"
    } else if result.job.stop_cause == Some(BackgroundJobStopCause::User) {
        ""
    } else {
        " (what still ran of it is ended)"
    };
    writeln!(output, "{}{note}", summary(&result.job))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::BackgroundJobState;

    fn job(plugin_id: &str, job_id: &str, state: BackgroundJobState) -> BackgroundJob {
        BackgroundJob {
            job: BackgroundJobRef {
                plugin_id: plugin_id.to_owned(),
                job_id: job_id.to_owned(),
            },
            command: "cargo build".to_owned(),
            state,
            holds_turn: state == BackgroundJobState::Running,
            started_at_ms: 1,
            runtime_ms: Some(187_000),
            exit_code: (state == BackgroundJobState::Exited).then_some(1),
            signal: None,
            stop_cause: None,
            remaining_processes: 0,
            error: None,
            output_bytes: 3,
            output_truncated: false,
        }
    }

    #[test]
    fn a_list_shows_command_state_and_run_time() {
        let list = BackgroundJobList {
            jobs: vec![
                job("a", "job-1", BackgroundJobState::Running),
                job("a", "job-2", BackgroundJobState::Exited),
            ],
            more: true,
            unavailable_plugins: vec!["b".to_owned()],
        };
        let mut text = Vec::new();
        write_list(&mut text, &list, false).unwrap();
        assert_eq!(
            String::from_utf8(text).unwrap(),
            "job-1\trunning\t3m 07s\tcargo build\njob-2\texited 1\t3m 07s\tcargo build\nolder jobs are not listed\njobs of b could not be read\n"
        );
        let mut json = Vec::new();
        write_list(&mut json, &list, true).unwrap();
        assert_eq!(
            serde_json::from_slice::<BackgroundJobList>(&json).unwrap(),
            list
        );
    }

    #[test]
    fn a_job_is_named_only_when_it_is_the_one() {
        let mut list = BackgroundJobList {
            jobs: vec![job("a", "job-1", BackgroundJobState::Running)],
            ..BackgroundJobList::default()
        };
        assert_eq!(named(&list, "job-1").unwrap().plugin_id, "a");
        assert!(named(&list, "job-2").is_err());
        list.jobs
            .push(job("b", "job-1", BackgroundJobState::Running));
        assert!(named(&list, "job-1").is_err());
    }

    #[test]
    fn a_stop_says_what_it_did() {
        let mut result = BackgroundJobStop {
            job: job("a", "job-1", BackgroundJobState::Exited),
            stopped: false,
        };
        let text = |result: &BackgroundJobStop| {
            let mut text = Vec::new();
            write_stop(&mut text, result, false).unwrap();
            String::from_utf8(text).unwrap()
        };
        assert_eq!(
            text(&result),
            "job-1: exited 1 after 3m 07s (it had already ended)\n"
        );
        result.stopped = true;
        result.job.stop_cause = Some(BackgroundJobStopCause::User);
        assert_eq!(text(&result), "job-1: stopped by user after 3m 07s\n");
        result.job.stop_cause = None;
        assert_eq!(
            text(&result),
            "job-1: exited 1 after 3m 07s (what still ran of it is ended)\n"
        );
    }

    #[test]
    fn a_stop_that_leaves_something_running_fails() {
        let mut result = BackgroundJobStop {
            job: job("a", "job-1", BackgroundJobState::Running),
            stopped: false,
        };
        result.job.stop_cause = Some(BackgroundJobStopCause::User);
        for (state, left, told) in [
            (BackgroundJobState::Running, 0, "job-1: stopping"),
            (
                BackgroundJobState::Exited,
                2,
                "job-1: stopped by user, 2 processes still run",
            ),
        ] {
            result.job.state = state;
            result.job.remaining_processes = left;
            for json in [false, true] {
                let mut output = Vec::new();
                let error = write_stop(&mut output, &result, json).unwrap_err();
                assert_eq!(error.exit_code(), 1);
                assert!(error.to_string().contains(told), "{error}");
                assert_eq!(output.is_empty(), !json, "JSON still tells the job");
            }
        }
    }

    /// Follow a job whose reads are answered by `answers`, in order. Returns the text, the
    /// offsets asked for and how it ended.
    async fn followed(
        answers: Vec<Result<BackgroundJobOutput, ClientError>>,
    ) -> (String, Vec<Option<u64>>, Result<(), CliError>) {
        let answers = std::sync::Mutex::new(std::collections::VecDeque::from(answers));
        let asked = std::sync::Mutex::new(Vec::new());
        let mut text = String::new();
        let read = async |offset| {
            asked.lock().unwrap().push(offset);
            answers
                .lock()
                .unwrap()
                .pop_front()
                .expect("one more answer")
        };
        let result = follow(read, false, |output| {
            text.push_str(&output.text);
            Ok(())
        })
        .await;
        assert!(answers.lock().unwrap().is_empty(), "every answer was read");
        (text, asked.into_inner().unwrap(), result)
    }

    fn part(state: BackgroundJobState, offset: u64, text: &str) -> BackgroundJobOutput {
        let mut job = job("a", "job-1", state);
        job.output_bytes = offset + text.len() as u64;
        BackgroundJobOutput {
            next_offset: job.output_bytes,
            job,
            offset,
            text: text.to_owned(),
        }
    }

    fn refused(code: &str) -> ClientError {
        ClientError::Server {
            code: code.to_owned(),
            message: "no".to_owned(),
        }
    }

    fn away() -> ClientError {
        ClientError::Transport(bcode_ipc::IpcTransportError::Io(
            std::io::ErrorKind::ConnectionRefused.into(),
        ))
    }

    #[tokio::test(start_paused = true)]
    async fn following_goes_on_after_a_daemon_restart_and_a_plugin_timeout() {
        let (text, asked, result) = followed(vec![
            Ok(part(BackgroundJobState::Running, 4, "one\n")),
            Err(away()),
            Err(away()),
            Err(refused("background_job_unavailable")),
            Ok(part(BackgroundJobState::Exited, 8, "two\n")),
        ])
        .await;
        result.unwrap();
        assert_eq!(text, "one\ntwo\n");
        assert_eq!(asked, [None, Some(8), Some(8), Some(8), Some(8)]);
    }

    #[tokio::test(start_paused = true)]
    async fn following_ends_when_the_job_is_gone_or_nobody_answers() {
        let (_, _, result) = followed(vec![Err(refused("background_job_not_found"))]).await;
        assert!(result.is_err());
        let (_, asked, result) =
            followed((0..MAX_FOLLOW_FAILURES).map(|_| Err(away())).collect()).await;
        assert!(result.is_err());
        assert_eq!(asked.len(), MAX_FOLLOW_FAILURES as usize);
    }
}
