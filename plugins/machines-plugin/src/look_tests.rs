use super::*;
use crate::{
    choose::{Which, choose},
    fleet::{Fleet, asking, git, working},
};

async fn seen(fleet: &Fleet, at: At) -> MachineLook {
    seen_within(fleet, at, LIMIT).await
}

async fn seen_within(fleet: &Fleet, at: At, limit: Duration) -> MachineLook {
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let chosen = choose(&providers, &Which::new(&[], true)).await;
    let one = &chosen.machines[0];
    look(one.provider, &one.machine, at, limit)
        .await
        .expect("look")
}

#[tokio::test]
async fn one_look_tells_what_a_machine_is_short_of_and_what_is_only_there() {
    let fleet = Fleet::new(["web"]);
    let checkout = fleet.home("web").join("work/a b");
    std::fs::create_dir_all(&checkout).expect("directory");
    git(&checkout, &["init", "-q", "-b", "tabs"]);
    git(&checkout, &["commit", "-q", "--allow-empty", "-m", "one"]);
    std::fs::write(checkout.join("new"), "").expect("file");
    fleet.agents("web", &[working("Tabs")]);

    let look = seen(&fleet, At::Everything).await;
    assert_eq!(look.problems, Vec::<String>::new());
    let resources = look.resources;
    assert!(resources.disk_total_bytes > resources.disk_free_bytes);
    assert!(resources.disk_free_bytes.is_some() && resources.load_hundredths.is_some());
    assert!(resources.memory_total_bytes.is_some() && resources.processors.is_some());
    assert_eq!(
        look.checkouts,
        [CheckoutStatus {
            directory: "work/a b".to_owned(),
            branch: Some("tabs".to_owned()),
            unread: false,
            uncommitted_files: 1,
            unpushed_commits: 1,
            stashes: 0,
            pull_request: None,
        }]
    );
    assert_eq!(look.agents[0].state, AgentState::Working);
    assert_eq!(look.agents[0].model.as_deref(), Some("large"));

    let look = seen(&fleet, At::Agents).await;
    assert!(look.checkouts.is_empty() && look.agents.len() == 1);
}

/// A machine with a checkout in `site` and an agent that works. Git does this there.
fn with_git(git_does: &str) -> Fleet {
    let fleet = Fleet::new(["web"]);
    let checkout = fleet.home("web").join("site");
    std::fs::create_dir_all(&checkout).expect("directory");
    git(&checkout, &["init", "-q", "-b", "tabs"]);
    fleet.agents("web", &[working("Tabs")]);
    fleet.program(
        "web",
        "git",
        &format!("#!/bin/sh\nPATH=${{PATH#*:}}\n{git_does}\nexec git \"$@\"\n"),
    );
    fleet
}

#[tokio::test]
async fn a_checkout_that_git_cannot_read_is_not_told_as_clean() {
    let fails = "case \"$*\" in *status*) echo '?? a'; exit 128 ;; esac";
    let look = seen(&with_git(fails), At::Everything).await;
    let [checkout] = &look.checkouts[..] else {
        panic!("{look:?}");
    };
    assert!(checkout.unread);
    assert_eq!(checkout.uncommitted_files, 1);
    assert!(!look.checkouts_unknown);
}

#[tokio::test]
async fn slow_git_hides_neither_the_agents_nor_itself() {
    let fleet = with_git("case \"$*\" in *status*) exec sleep 20 ;; esac");
    let look = seen_within(&fleet, At::Everything, Duration::from_secs(2)).await;
    assert_eq!(look.agents[0].state, AgentState::Working);
    assert!(look.checkouts_unknown && !look.agents_unknown);
    assert_eq!(
        look.problems,
        ["not all is known: did not answer within 2 seconds"]
    );
    // Nor does a service that hangs.
    let fleet = Fleet::new(["web"]);
    fleet.program("web", "bcode", "#!/bin/sh\nexec sleep 20\n");
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let chosen = choose(&providers, &Which::new(&[], true)).await;
    let one = &chosen.machines[0];
    let limit = Duration::from_secs(1);
    let error = super::look(one.provider, &one.machine, At::Agents, limit).await;
    assert_eq!(error, Err("did not answer within 1 seconds".to_owned()));
}

#[tokio::test]
async fn checkouts_beyond_the_fiftieth_are_not_dropped_silently() {
    let fleet = Fleet::new(["web"]);
    fleet.program("web", "git", "#!/bin/sh\nexit 0\n");
    for at in 0..51 {
        let directory = fleet.home("web").join(format!("many/{at}/.git"));
        std::fs::create_dir_all(directory).expect("directory");
    }
    let look = seen(&fleet, At::Everything).await;
    assert_eq!(look.checkouts.len(), 50);
    assert!(look.checkouts_unknown && look.problems.len() == 1);
}

#[tokio::test]
async fn the_pull_request_of_a_branch_is_told_with_its_checkout() {
    let fleet = with_git("");
    let site = fleet.home("web").join("site");
    git(&site, &["commit", "-q", "--allow-empty", "-m", "one"]);
    git(&site, &["update-ref", "refs/remotes/origin/tabs", "HEAD"]);
    fleet.program("web", "gh", "#!/bin/sh\necho '7 https://example.com/7'\n");
    let look = seen(&fleet, At::Everything).await;
    let request = look.checkouts[0].pull_request.as_ref().expect("request");
    assert_eq!(
        (request.number, &*request.url),
        (7, "https://example.com/7")
    );
}

#[tokio::test]
async fn a_machine_whose_bcode_cannot_tell_is_no_machine_without_agents() {
    let fleet = Fleet::new(["web"]);
    fleet.program("web", "bcode", "#!/bin/sh\nexit 2\n");
    let look = seen(&fleet, At::Agents).await;
    assert!(look.agents_unknown && look.agents.is_empty());
    assert_eq!(look.problems.len(), 2, "{:?}", look.problems);
}

#[test]
fn a_newer_bcode_is_understood_as_far_as_possible() {
    let mut ask = asking("Tabs", "p1", "Run ls");
    ask.working_directory = Some("/home/me/web".into());
    ask.created_at_ms = Some(7);
    let mut newer = serde_json::to_value(working("Docs")).expect("session");
    newer["glance"]["activity"]["states"] = serde_json::json!(["dreaming"]);
    newer["glance"]["work"]["outcome"] = serde_json::json!({"outcome": "dreamt"});
    let report = |version: u32| {
        let sessions = serde_json::json!([ask, newer, {"glance": 1}]);
        format!(
            "Welcome!\n{{}}\n{}\n--- load 2.5\n--- end\n",
            serde_json::json!({"version": version, "observed_at_ms": 1, "sessions": sessions})
        )
    };
    let whole = |version| read(&report(version), At::Agents, None).expect("look");
    let look = whole(SESSION_STATUS_VERSION);
    assert_eq!(look.resources.load_hundredths, Some(250));
    let state = |title: &str| {
        let found = look.agents.iter();
        let mut found = found.filter(|agent| agent.title.as_deref() == Some(title));
        found.next().expect("agent").state.clone()
    };
    assert_eq!(state("Docs"), AgentState::Unknown);
    let AgentState::NeedsAnswer { asks } = state("Tabs") else {
        panic!("asks");
    };
    assert_eq!((&*asks[0].id, &*asks[0].text), ("p1", "Run ls"));
    assert_eq!(look.problems.len(), 1, "{:?}", look.problems);
    // One may work that is not understood.
    assert!(look.agents_unknown);

    let look = whole(SESSION_STATUS_VERSION + 1);
    assert!(look.agents_unknown && look.problems.len() == 1);
}

#[test]
fn an_older_bcode_tells_which_agents_stopped() {
    let session = |id: bcode_session_models::SessionId| {
        serde_json::json!({
            "id": id, "client_count": 0, "created_at_ms": 1, "updated_at_ms": 1,
        })
    };
    let ids = [(); 4].map(|()| bcode_session_models::SessionId::new());
    let mut output = "--- earlier bcode 0.0.1\n".to_owned();
    for id in ids {
        output += &(session(id).to_string() + "\n");
    }
    for (id, states) in ids
        .iter()
        .zip([r#"["running"]"#, r#"["idle"]"#, r#"["unknown"]"#])
    {
        output += &[&id.to_string(), "\t", states, "\n"].concat();
    }
    let look = read(&(output + "--- end\n"), At::Agents, None).expect("look");
    let state = |id| {
        let mut agents = look.agents.iter();
        let found = agents.find(|agent| agent.session_id == id);
        found.expect("agent").state.clone()
    };
    let expected = [
        AgentState::Working,
        AgentState::Ended,
        AgentState::Unknown,
        AgentState::Unknown,
    ];
    assert_eq!(ids.map(state), expected);
}

#[test]
fn a_limit_is_told_with_whether_the_agent_goes_on() {
    use SessionActivityState::{Idle, LimitWait, Queued, Running};
    let told = |states: &[SessionActivityState], goes_on| {
        let outcome = SessionGlanceOutcome::UsageLimit {
            reason: None,
            until_ms: None,
            goes_on,
        };
        state(states, Some(outcome), Vec::new(), 1, 1)
    };
    let limited = |goes_on| AgentState::UsageLimit {
        reason: None,
        until_ms: None,
        goes_on,
    };
    assert_eq!(told(&[Running], true), limited(true));
    assert_eq!(told(&[Idle], true), limited(true));
    assert_eq!(told(&[Idle], false), limited(false));
    // An external agent that waits.
    assert_eq!(told(&[LimitWait], true), limited(true));
    assert_eq!(told(&[LimitWait], false), limited(false));
    // What waits behind the limit does not run.
    assert_eq!(told(&[Queued], false), limited(false));
    assert_eq!(told(&[Running], false), AgentState::Working);
    // One that a limit stopped stays that until the limit ends, whatever its Bcode still has open.
    let until = |until_ms| {
        let outcome = SessionGlanceOutcome::UsageLimit {
            reason: None,
            until_ms: Some(until_ms),
            goes_on: false,
        };
        state(&[Running], Some(outcome), Vec::new(), 100, 100)
    };
    assert!(matches!(until(101), AgentState::UsageLimit { .. }));
    assert_eq!(until(100), AgentState::Working);
}

#[test]
fn an_unobserved_turn_stays_unknown_until_recovery_reports_the_failure() {
    use SessionActivityState::{Failed, Running, Unknown};
    let unfinished = |activity| {
        state(
            &[activity],
            Some(SessionGlanceOutcome::Unfinished),
            Vec::new(),
            1,
            1,
        )
    };
    assert_eq!(unfinished(Running), AgentState::Working);
    assert_eq!(unfinished(Unknown), AgentState::Unknown);
    let reason = Some("Inspect tool effects before retrying".to_owned());
    let outcome = SessionGlanceOutcome::Failed {
        reason: reason.clone(),
    };
    assert_eq!(
        state(&[Failed], Some(outcome), Vec::new(), 1, 1),
        AgentState::Failed { reason }
    );
}

#[test]
fn a_missing_start_shows_the_tool_and_announcement_time_before_general_silence() {
    let mut session = working("testing");
    session.glance.work.tool_wait = Some(
        serde_json::from_value(serde_json::json!({
            "tool": "Bash", "since_ms": 123
        }))
        .unwrap(),
    );
    session.glance.work.last_activity_ms = Some(180_123);
    let seen = agent(session, 180_123);
    assert_eq!(
        seen.state,
        AgentState::Silent {
            since_ms: 123,
            tool: Some("Bash".into())
        }
    );
}
