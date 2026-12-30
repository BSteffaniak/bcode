use super::*;
use crate::{
    config::{self, RunConfig, Unreachable},
    fleet::git,
    runs::{
        Shown,
        attached::{FromHere, run_from_here},
        service::tests::{Computer, Direct, followed, request, started, told_over},
    },
};
use bcode_machine_models::folders::FileChange;
use std::{fs, time::Duration};

/// A folder here with something committed.
fn folder() -> tempfile::TempDir {
    let folder = tempfile::tempdir().expect("directory");
    git(folder.path(), &["init", "-q", "-b", "main"]);
    for (file, text) in [("below/file", "one\n"), (".gitattributes", "* text=auto\n")] {
        write(folder.path(), file, text);
    }
    git(folder.path(), &["add", "-A"]);
    git(folder.path(), &["commit", "-q", "-m", "first"]);
    folder
}

fn write(folder: &Path, file: &str, text: &str) {
    let file = folder.join(file);
    fs::create_dir_all(file.parent().expect("above")).expect("directory");
    fs::write(file, text).expect("written");
}

async fn taken(folder: &Path) -> RunFolder {
    let request = TakeRequest {
        folder: folder.display().to_string(),
        also: Vec::new(),
        large: false,
    };
    RunFolder {
        state: take(request).await.expect("taken").state,
        directory: None,
        copy: None,
        ignore_changes: false,
    }
}

fn wanted(run: &str) -> BringRequest {
    BringRequest {
        run: run.to_owned(),
        paths: None,
        large: false,
    }
}

#[tokio::test]
async fn a_command_has_the_folder_and_what_it_changes_comes_back() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let here = folder();
    write(here.path(), "new", "not committed\n");
    let mut wants = request("cat file ../new; echo two >file; rm ../new; echo x >../made");
    wants.folder = Some(RunFolder {
        directory: Some("below".to_owned()),
        ..taken(here.path()).await
    });
    started(&engine, &wants).await;
    let (run, printed) = followed(&engine, &wants.id, [0; 2]).await;
    assert_eq!((run.exit_code, run.changed_files), (Some(0), Some(3)));
    assert_eq!(printed[0], b"one\nnot committed\n");
    let changes = engine.changes(&wants.id).expect("changes");
    let changes: Vec<_> = (changes.files.iter())
        .map(|one| (&*one.path, one.change))
        .collect();
    let all = [
        ("below/file", FileChange::Modified),
        ("made", FileChange::Added),
        ("new", FileChange::Removed),
    ];
    assert_eq!(changes, all);
    // Nothing happened here so far, and only what is wanted does.
    assert!(here.path().join("new").exists());
    let some = BringRequest {
        paths: Some(vec!["made".to_owned()]),
        ..wanted(&wants.id)
    };
    assert_eq!(engine.bring(some).await.expect("brought").written, ["made"]);
    write(here.path(), "below/file", "mine\n");
    // The next server knows it too.
    let engine = computer.engine();
    let brought = engine.bring(wanted(&wants.id)).await.expect("brought");
    assert_eq!(brought.written, ["new"]);
    assert_eq!(brought.conflicts[0].path, "below/file");
    let other = brought.conflicts[0].other.as_deref().expect("beside");
    assert_eq!(fs::read_to_string(other).expect("other"), "two\n");
    let mine = fs::read_to_string(here.path().join("below/file"));
    assert_eq!(mine.expect("file"), "mine\n");

    // One that changes nothing says so, and one that is not to be looked at says nothing.
    for (ignores, wanted) in [(false, Some(0)), (true, None)] {
        let mut wants = request("true");
        wants.folder = Some(RunFolder {
            ignore_changes: ignores,
            ..taken(here.path()).await
        });
        started(&engine, &wants).await;
        let run = told_over(&engine, &wants.id).await;
        assert_eq!((run.exit_code, run.changed_files), (Some(0), wanted));
    }
}

#[tokio::test]
async fn commands_in_one_working_copy_run_one_after_another() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let here = folder();
    let first_state = taken(here.path()).await;
    let mut first =
        request("touch ~/began; while [ ! -e ~/go ]; do sleep 0.1; done; cat below/file");
    first.folder = Some(first_state);
    started(&engine, &first).await;
    computer.appears("began").await;
    write(here.path(), "below/file", "later\n");
    let mut second = request("cat below/file");
    second.folder = Some(taken(here.path()).await);
    let mut apart = second.clone();
    apart.id = uuid::Uuid::new_v4().to_string();
    if let Some(folder) = &mut apart.folder {
        folder.copy = Some("other".to_owned());
    }
    started(&engine, &second).await;
    started(&engine, &apart).await;
    // Another copy is free.
    let (_, printed) = followed(&engine, &apart.id, [0; 2]).await;
    assert_eq!(printed[0], b"later\n");
    let waits = engine
        .held(&second.id)
        .expect("known")
        .with(|now| now.kept.run.clone());
    assert_eq!(waits.state, RunState::Waiting);
    assert!(waits.detail.expect("why").contains("another command"));
    let error = engine.changes(&first.id).expect_err("it goes on");
    assert!(error.to_string().contains("goes on"));
    computer.fleet.write("web", "go", "");
    let (_, printed) = followed(&engine, &first.id, [0; 2]).await;
    assert_eq!(printed[0], b"one\n");
    let (_, printed) = followed(&engine, &second.id, [0; 2]).await;
    assert_eq!(printed[0], b"later\n");
}

#[tokio::test]
async fn a_folder_that_nobody_has_begins_nothing() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let here = folder();
    let mut wants = request("touch ~/ran");
    let mut known = taken(here.path()).await;
    known.directory = Some("../..".to_owned());
    wants.folder = Some(known.clone());
    assert!(Arc::clone(&engine).start(wants.clone()).await.is_err());
    known.directory = None;
    known.state = format!("{}{}", &known.state[..17], "0".repeat(40));
    wants.folder = Some(known);
    started(&engine, &wants).await;
    let run = told_over(&engine, &wants.id).await;
    assert_eq!(run.state, RunState::NotStarted);
    assert!(run.detail.expect("why").contains("take it again"));
    assert!(!computer.is_there("ran"));
}

#[tokio::test]
async fn the_command_line_sends_the_folder_and_brings_it_back() {
    let computer = Computer::new(|_| {});
    let direct = Direct(computer.engine());
    let here = folder();
    let shown = || Shown::to(std::io::sink(), std::io::sink());
    let mut wants = FromHere {
        directory: here.path().join("below"),
        command: "cat >given; pwd >>~/ran; exit 5".to_owned(),
        settings: RunConfig {
            changed: config::Changes::Always,
            ..RunConfig::default()
        },
        large: false,
        limit: None,
    };
    let done = run_from_here(&direct, "web", &wants, &b"from here"[..], shown()).await;
    assert_eq!(done, Ok(5));
    let given = fs::read_to_string(here.path().join("below/given"));
    assert_eq!(given.expect("given"), "from here");
    let ran = computer.fleet.home("web").join("ran");
    assert!(fs::read_to_string(&ran).expect("ran").ends_with("/below\n"));

    // Without the machine, it fails or runs here, as is wanted.
    computer.fleet.write("web", "unreachable", "");
    fs::remove_file(here.path().join("below/given")).expect("removed");
    "cat >given; exit 6".clone_into(&mut wants.command);
    wants.settings.unreachable = Unreachable::Fail;
    let done = run_from_here(&direct, "web", &wants, &b""[..], shown()).await;
    assert!(done.expect_err("fails").contains("cannot be reached"));
    assert!(!here.path().join("below/given").exists());
    wants.settings.unreachable = Unreachable::Here;
    let done = run_from_here(&direct, "web", &wants, &b"kept"[..], shown());
    let done = tokio::time::timeout(Duration::from_secs(60), done).await;
    assert_eq!(done.expect("in time"), Ok(6));
    let given = fs::read_to_string(here.path().join("below/given"));
    assert_eq!(given.expect("given"), "kept");
}
