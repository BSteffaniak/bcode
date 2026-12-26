use super::*;
use crate::{
    choose::{Which, choose},
    fleet::{Fleet, asking, git, working},
};

async fn seen(fleet: &Fleet, at: At) -> MachineLook {
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let chosen = choose(&providers, &Which::new(&[], true)).await;
    let one = &chosen.machines[0];
    look(one.provider, &one.machine, at, LIMIT)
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

#[tokio::test]
async fn a_machine_whose_bcode_cannot_tell_is_no_machine_without_agents() {
    let fleet = Fleet::new(["web"]);
    fleet.write("web", "bin/bcode", "#!/bin/sh\nexit 2\n");
    let look = seen(&fleet, At::Agents).await;
    assert!(look.agents_unknown && look.agents.is_empty());
    assert_eq!(look.problems.len(), 2, "{:?}", look.problems);
}

#[test]
fn a_newer_bcode_is_understood_as_far_as_possible() {
    let mut ask = asking("Tabs", "p1", "Run ls");
    ask.working_directory = Some("/home/me/web".into());
    let mut newer = serde_json::to_value(working("Docs")).expect("session");
    newer["glance"]["activity"]["states"] = serde_json::json!(["dreaming"]);
    newer["glance"]["work"]["outcome"] = serde_json::json!({"outcome": "dreamt"});
    let report = |version: u32| {
        let sessions = serde_json::json!([ask, newer, {"glance": 1}]);
        format!(
            "Welcome!\n{{}}\n{}\n--- load 2.5\n",
            serde_json::json!({"version": version, "observed_at_ms": 1, "sessions": sessions})
        )
    };
    let look = read(&report(SESSION_STATUS_VERSION));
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
    assert!(!look.agents_unknown);

    let look = read(&report(SESSION_STATUS_VERSION + 1));
    assert!(look.agents_unknown && look.problems.len() == 1);
}
