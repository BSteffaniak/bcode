use super::*;
use bcode_machine_models::MACHINE_STATUS_VERSION;
use bcode_session_models::SessionId;

struct Computer(tempfile::TempDir);

impl Computer {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("directory");
        record::use_directory(directory.path().join("machines"));
        std::fs::create_dir_all(directory.path().join("machines/looks")).expect("looks");
        Self(directory)
    }

    fn machine(&self, id: &str, record: &Record, look: Option<&MachineLook>) {
        let write = |directory: &str, text: String| {
            let path = self
                .0
                .path()
                .join(directory)
                .join(format!("boat-{id}.json"));
            std::fs::write(path, text).expect("written");
        };
        write("machines", serde_json::to_string(record).expect("record"));
        if let Some(look) = look {
            write("machines/looks", serde_json::to_string(look).expect("look"));
        }
    }

    /// A checkout with this address as its origin.
    fn checkout(&self, origin: &str) -> String {
        let directory = self.0.path().join("checkout");
        for arguments in [&["init", "-q"][..], &["remote", "add", "origin", origin]] {
            std::fs::create_dir_all(&directory).expect("checkout");
            let done = std::process::Command::new("git")
                .arg("-C")
                .arg(&directory)
                .args(arguments)
                .status()
                .expect("git");
            assert!(done.success());
        }
        directory.to_string_lossy().into_owned()
    }
}

fn record(name: &str, origin: Option<&str>) -> Record {
    Record {
        name: Some(name.to_owned()),
        origin: origin.map(str::to_owned),
        ..Record::default()
    }
}

fn agent(title: &str, state: AgentState, last_activity_ms: u64) -> AgentStatus {
    AgentStatus {
        session_id: SessionId::new(),
        parent_id: None,
        title: Some(title.to_owned()),
        directory: Some("/home/user/web".to_owned()),
        state,
        created_at_ms: None,
        last_activity_ms,
        last_text: None,
        harness: Some("some-agent".to_owned()),
        model: Some("some-model".to_owned()),
        sign_in: None,
        queued_messages: 0,
    }
}

fn look(agents: &[AgentStatus]) -> MachineLook {
    serde_json::from_value(serde_json::json!({
        "version": MACHINE_STATUS_VERSION,
        "observed_at_ms": 900,
        "agents": agents,
    }))
    .expect("look")
}

fn ask(directory: Option<String>, limit: u32) -> Vec<ElsewhereSession> {
    list(&ListElsewhereSessionsRequest {
        working_directory: directory,
        limit,
    })
    .sessions
}

#[test]
fn sessions_are_told_from_what_is_kept_newest_first() {
    let computer = Computer::new();
    let old = agent("old", AgentState::Finished, 1);
    let new = agent("new", AgentState::Working, 3);
    let asks = agent("asks", AgentState::NeedsAnswer { asks: Vec::new() }, 2);
    let id = new.session_id;
    let web = record("web", Some("git@example.com:me/web.git"));
    computer.machine("1", &web, Some(&look(&[old, new])));
    computer.machine("2", &record("api", None), Some(&look(&[asks])));
    // Nobody looked at this one yet.
    computer.machine("3", &record("fresh", None), None);

    let checkout = computer.checkout("https://example.com/me/web");
    let told = ask(Some(checkout), 10);
    let titles: Vec<_> = told.iter().filter_map(|one| one.title.as_deref()).collect();
    assert_eq!(titles, ["new", "asks", "old"]);
    assert_eq!(
        told.iter().map(|one| one.state).collect::<Vec<_>>(),
        [
            ElsewhereSessionState::Works,
            ElsewhereSessionState::Waits,
            ElsewhereSessionState::Idle
        ]
    );
    assert_eq!(told[0].place, "web");
    assert_eq!(told[0].project.as_deref(), Some("me/web"));
    assert!(told[0].here && !told[1].here);
    assert_eq!(told[0].seen_at_ms, 900);
    assert_eq!(
        told[0].open,
        ["machine", "open", "boat/web", &format!("--session={id}")]
    );
    assert_eq!(ask(None, 1).len(), 1, "no more than asked for");
    assert!(ask(None, 10).iter().all(|one| !one.here));
}

#[test]
fn a_machine_that_must_have_ended_is_left_out() {
    let computer = Computer::new();
    let ended = Record {
        gone: Some(1),
        ..record("web", None)
    };
    let its = look(&[agent("lost", AgentState::Finished, 1)]);
    computer.machine("1", &ended, Some(&its));
    assert_eq!(ask(None, 10), []);
}
