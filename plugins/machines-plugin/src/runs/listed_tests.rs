use super::{
    super::{
        folders::tests::{folder, taken, write},
        owned::Kept,
        service::tests::{Between, Computer, Direct, request, started, told_over},
        tests::Seen,
    },
    *,
};
use bcode_machine_models::runs::RunMachine;
use clap::Parser as _;
use std::sync::Arc;

#[derive(Debug, clap::Parser)]
struct Line {
    #[command(flatten)]
    options: Options,
}

/// Does what a command line after `bcode machine runs` asks for. Returns what it told, with its status and what
/// the command printed.
async fn does_it(server: &dyn Server, line: &str) -> (Result<(String, u8), String>, String) {
    let line = Line::try_parse_from(std::iter::once("runs").chain(line.split_whitespace()));
    let output = Seen::default();
    let shown = Shown::to(output.clone(), std::io::sink());
    let done = act(server, line.expect("understood").options, shown);
    let done = tokio::time::timeout(Duration::from_secs(60), done).await;
    (
        done.expect("in time"),
        String::from_utf8(output.all()).expect("text"),
    )
}

fn known(id: &str, machine: &str, state: RunState) -> Run {
    let on = RunMachine {
        provider: "boat".to_owned(),
        id: format!("m-{machine}"),
        name: machine.to_owned(),
    };
    let mut wants = request("cargo test\n--workspace");
    (wants.id, wants.machine) = (id.to_owned(), machine.to_owned());
    Run {
        state,
        began_at_ms: Some(1_000),
        ..Kept::new(wants, Some(on), false).run
    }
}

#[tokio::test]
async fn an_agent_sees_reads_awaits_and_ends_commands() {
    let computer = Computer::new(|_| {});
    let direct = Direct(computer.engine());
    let mut wants = request("echo one; while [ ! -e go ]; do sleep 0.05; done; echo two; exit 3");
    wants.session = Some("1a2b3c4d-0000".to_owned());
    started(&direct.0, &wants).await;
    let id = short(&wants.id);
    computer.fleet.write("web", "other", "");

    let (told, _) = does_it(&direct, "").await;
    let (rows, _) = told.expect("listed");
    let row: Vec<_> = rows.lines().nth(1).expect("row").split("  ").collect();
    assert_eq!(row[0], id, "{rows}");
    assert!(rows.contains("session 1a2b3c4d"), "{rows}");
    for (names, is_there) in [("web", true), ("w*", true), (id, true), ("db", false)] {
        let (told, _) = does_it(&direct, names).await;
        assert_eq!(!told.expect("listed").0.is_empty(), is_there, "{names}");
    }

    // What there is so far, and the command goes on.
    let held = direct.0.held(&wants.id).expect("known");
    super::super::service::tests::runs(&held).await;
    let mut printed = String::new();
    while printed.is_empty() {
        let (told, new) = does_it(&direct, &format!("read web/{id}")).await;
        assert_eq!(told, Ok((String::new(), 0)));
        printed = new;
    }
    assert_eq!(printed, "one\n");
    let (told, _) = does_it(&direct, &format!("wait {id} --timeout 0.002")).await;
    assert_eq!(told, Ok((String::new(), TIME_IS_UP)));
    let (told, _) = does_it(&direct, &format!("forget {id}")).await;
    assert!(told.expect_err("it goes on").contains("runs end"));

    // Whoever waits hears of the end, and one that follows as well.
    let (awaits, follows) = (format!("wait {id}"), format!("read {id} --follow"));
    let ((waited, _), read, ()) = tokio::join!(
        does_it(&direct, &awaits),
        does_it(&direct, &follows),
        async { computer.fleet.write("web", "go", "") }
    );
    let (said, status) = waited.expect("waited");
    assert_eq!(status, 3);
    assert!(
        said.contains("exit 3") && said.contains("runs read"),
        "{said}"
    );
    assert_eq!(read, (Ok((String::new(), 3)), "one\ntwo\n".to_owned()));
    let (told, _) = does_it(&direct, &format!("end {id}")).await;
    assert!(told.expect("told").0.contains("over already"));
    let (told, _) = does_it(&direct, &format!("forget {id}")).await;
    assert!(told.is_ok());
    let (told, _) = does_it(&direct, &awaits).await;
    assert!(told.expect_err("forgotten").contains("runs --all"));

    // One that is ended failed.
    let wants = request("sleep 60");
    started(&direct.0, &wants).await;
    let id = short(&wants.id);
    let (told, _) = does_it(&direct, &format!("cancel {id}")).await;
    assert!(told.expect("told").0.contains("runs wait"));
    let (told, _) = does_it(&direct, &format!("wait {id}")).await;
    let (told, status) = told.expect("waited");
    assert!(told.contains("cancelled") && status != 0, "{told}");
}

#[tokio::test]
async fn whoever_waits_hears_of_the_end_also_after_a_restart() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let wants = [
        request("true"),
        request("while [ ! -e go ]; do sleep 0.05; done"),
    ];
    for wants in &wants {
        started(&engine, wants).await;
    }
    told_over(&engine, &wants[0].id).await;
    let ids = wants.each_ref().map(|wants| short(&wants.id)).join(",");
    let next = computer.restarts(engine).await;
    let server = Between::new(Arc::clone(&next));
    let line = format!("wait {ids}");
    let (waited, ()) = tokio::join!(does_it(&server, &line), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        computer.fleet.write("web", "go", "");
    });
    let (told, status) = waited.0.expect("waited");
    assert_eq!((status, told.lines().count()), (0, 2), "{told}");
}

#[tokio::test]
async fn a_look_makes_no_command_begin() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    computer.fleet.write("web", "unreachable", "");
    let wants = request("touch began");
    started(&engine, &wants).await;
    let next = computer.restarts(engine).await;
    std::fs::remove_file(computer.fleet.home("web").join("unreachable")).expect("removed");
    let direct = Direct(next);
    let id = short(&wants.id);
    let (told, _) = does_it(&direct, &format!("read {id}")).await;
    assert_eq!(told, Ok((String::new(), 0)));
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!computer.is_there("began"));
    // Whoever waits for its end means it to begin.
    let (told, _) = does_it(&direct, &format!("wait {id}")).await;
    assert_eq!(told.expect("waited").1, 0);
    assert!(computer.is_there("began"));
}

#[tokio::test]
async fn what_a_command_changed_is_not_forgotten_unseen() {
    let computer = Computer::new(|_| {});
    let direct = Direct(computer.engine());
    let here = folder();
    let mut ids = Vec::new();
    for command in ["echo there >new", "echo more >>new"] {
        let mut wants = request(command);
        wants.folder = Some(taken(here.path()).await);
        started(&direct.0, &wants).await;
        assert_eq!(told_over(&direct.0, &wants.id).await.changed_files, Some(1));
        ids.push(wants.id);
    }
    let first = short(&ids[0]);
    let (told, _) = does_it(&direct, &format!("forget {first}")).await;
    let why = told.expect_err("only there");
    assert!(
        why.contains("1 file ") && why.contains("runs bring"),
        "{why}"
    );

    // One that changed here too is told by the exit status, and nothing is only there any more.
    write(here.path(), "new", "here\n");
    let (told, _) = does_it(&direct, &format!("bring {first}")).await;
    assert_eq!(told.expect("brought").1, 1);
    let next = Direct(computer.restarts(direct.0).await);
    let (told, _) = does_it(&next, &format!("forget {first}")).await;
    assert!(told.is_ok(), "{told:?}");

    std::fs::remove_file(here.path().join("new")).expect("removed");
    let second = short(&ids[1]);
    let (told, _) = does_it(&next, &format!("bring {second}")).await;
    assert_eq!(told.expect("brought").1, 0);
    let (told, _) = does_it(&next, &format!("end {}", &second[..4])).await;
    assert!(told.expect_err("short").contains("eight letters"));
    let (told, _) = does_it(&next, &format!("forget {second} --with-changes")).await;
    assert!(told.is_ok(), "{told:?}");
}

#[test]
fn every_way_of_naming_a_command_means_the_same() {
    let runs = [
        known("3f9a21c0-aaaa", "web", RunState::Running),
        known("3f9a77c0-bbbb", "db", RunState::Ended),
        known("beef0000-cccc", "beef", RunState::Running),
    ];
    let mean = |word: &str| meant(&runs, &["dead0000-1".to_owned()], word).map(|run| &*run.id);
    for word in [
        "3f9a2",
        "3F9A21C0",
        "3f9a21c0-aaaa",
        "web/3f9a",
        "boat/web/3f9a21c0",
    ] {
        assert_eq!(mean(word), Ok("3f9a21c0-aaaa"), "{word}");
    }
    assert!(mean("3f9a").expect_err("two").contains("3f9a77c0-bbbb"));
    assert!(
        mean("db/3f9a21")
            .expect_err("elsewhere")
            .contains("runs --all")
    );
    assert!(mean("fly/web/3f9a").is_err());
    // Too short, or the name of a machine.
    assert!(mean("3f9").is_err());
    let told = mean("web").expect_err("a machine");
    assert!(
        told.contains("3f9a21c0") && !told.contains("beef0000"),
        "{told}"
    );
    assert!(mean("dead").expect_err("damaged").contains("later version"));

    let hint = named_like("web/3f9a21c0").expect("a command");
    assert!(
        hint.contains("wait 3f9a21c0") && hint.contains("end 3f9a21c0"),
        "{hint}"
    );
    assert_eq!((named_like("web"), named_like("beef")), (None, None));
}

#[test]
fn a_command_is_told_in_one_line() {
    let mut run = known("3f9a21c0-aaaa", "web", RunState::Waiting);
    run.detail = Some("web is off".to_owned());
    let (state, since, what) = brief(&run, 61_000);
    assert_eq!((&*state, since), ("command waiting", span(60_000)));
    assert_eq!(what, "3f9a21c0 cargo test --workspace · web is off");
    assert!(one_line(&"é".repeat(200)).chars().count() <= 81);
    assert!(is_on(&run, "boat", "m-web", "other"));
    assert!(!is_on(&run, "boat", "m-other", "web"));
    run.on = None;
    assert!(is_on(&run, "boat", "m-other", "web"));

    for (stop, exit_code, expected) in [
        (None, Some(4), 4),
        (Some(RunStop::Limit), Some(143), 143),
        (Some(RunStop::InputLost), Some(0), FAILED),
        (None, None, FAILED),
    ] {
        run.state = RunState::Ended;
        (run.stop, run.exit_code) = (stop, exit_code);
        assert_eq!(status(&run), expected);
    }
}
