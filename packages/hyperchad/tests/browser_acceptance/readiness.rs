//! The readiness wait against daemons that are slow, silent or gone. Needs no browser.
use super::{ActixChild, BTreeMap, BcodeClient, Path, TestResult, plugin_ids, ready, require};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::time::{Duration, Instant};

/// Shorter than the silences below, so the wait has to outlast single attempts.
const ATTEMPT: Duration = Duration::from_millis(500);

fn locations(root: &Path) -> TestResult<bcode_config::StateLocationSet> {
    Ok(bcode_config::resolve_state_location_set_with_environment(
        &bcode_config::StateConfig::default(),
        &bcode_config::StateLocationSelection {
            root: Some(root.join("state")),
            profile: None,
        },
        &bcode_config::ConfigEnvironmentSnapshot::new(BTreeMap::new(), root.to_path_buf()),
    )?)
}

/// A private directory, and a client of the socket `ipc.sock` in it.
fn fixture() -> TestResult<(tempfile::TempDir, BcodeClient)> {
    // The first attempt of a process hashes its executable, and nothing else in its task goes on
    // meanwhile. That is about 1 GB here, for which a slow machine needs longer than the silences.
    // The daemon and the clients of a release have an embedded identity instead.
    let _ = bcode_ipc::ArtifactId::current();
    let directory = tempfile::tempdir()?;
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.path().join("ipc.sock"));
    let client = BcodeClient::for_state_location(endpoint, locations(directory.path())?.primary())
        .with_runtime_context(Some(super::runtime_context(directory.path())?))
        .with_connect_timeout(ATTEMPT);
    Ok((directory, client))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waits_through_attempts_that_a_starting_daemon_leaves_unanswered() -> TestResult<()> {
    let (directory, client) = fixture()?;
    let socket = directory.path().join("ipc.sock");
    let silence = ATTEMPT * 3;
    // Bound but not accepting, as a daemon is while it starts.
    let silent = UnixListener::bind(&socket)?;
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let server = async {
        tokio::time::sleep(silence).await;
        // Every attempt so far still waits in the queue of the listener.
        silent.set_nonblocking(true)?;
        let unanswered = std::iter::from_fn(|| silent.accept().ok()).count();
        drop(silent);
        std::fs::remove_file(&socket)?;
        bcode_server::run_embedded_with_locations_and_shutdown(
            bcode_ipc::IpcEndpoint::unix_socket(socket.clone()),
            super::config(),
            super::plugins()?,
            bcode_model_catalog::ModelCatalogResolver::embedded(),
            plugin_ids(),
            shutdown.clone(),
            Some(locations(directory.path())?),
        )
        .await?;
        TestResult::Ok(unanswered)
    };
    let wait = async {
        let started = Instant::now();
        let result = ready(&client, None, super::READY_LIMIT).await;
        shutdown.cancel();
        result.map(|()| started.elapsed())
    };
    let (server_result, waited) = tokio::join!(server, wait);
    let unanswered = server_result?;
    require(waited? >= silence, "nothing answered before the server ran")?;
    require(
        unanswered >= 2,
        &format!("the wait must outlast several unanswered attempts, not {unanswered}"),
    )
}

#[tokio::test]
async fn gives_up_on_a_silent_daemon_at_the_limit_of_the_whole_wait() -> TestResult<()> {
    let (directory, client) = fixture()?;
    let _silent = UnixListener::bind(directory.path().join("ipc.sock"))?;
    let limit = ATTEMPT * 3;
    let started = Instant::now();
    let error = ready(&client, None, limit)
        .await
        .expect_err("nothing answers")
        .to_string();
    require(started.elapsed() >= limit, "gave up before the limit")?;
    require(
        error.contains("not ready within 1.5s") && error.contains("timed out after 500ms"),
        &format!("the error must name the limit and the last attempt: {error}"),
    )
}

#[tokio::test]
async fn stops_waiting_for_a_backend_that_exited() -> TestResult<()> {
    let (_directory, client) = fixture()?;
    let mut backend = ActixChild(std::process::Command::new("false").spawn()?);
    let error = ready(&client, Some(&mut backend), super::READY_LIMIT)
        .await
        .expect_err("the backend is gone")
        .to_string();
    require(
        error.contains("exited before it was ready") && error.contains("; last attempt: "),
        &format!("the error must report the exit and the last attempt: {error}"),
    )
}
