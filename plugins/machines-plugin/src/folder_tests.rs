use super::*;
use crate::fleet::git as does;
use std::os::unix::fs::{PermissionsExt as _, symlink};

/// A folder here, and the home of a machine.
struct Two {
    here: tempfile::TempDir,
    there: tempfile::TempDir,
}

impl Two {
    /// With a file that is committed.
    fn new() -> Self {
        let [here, there] = [(); 2].map(|()| tempfile::tempdir().expect("directory"));
        let two = Self { here, there };
        fs::create_dir(two.top()).expect("directory");
        does(&two.top(), &["init", "-q", "-b", "main"]);
        two.write("kept", "one\n");
        two.write(".gitignore", "/built\n");
        does(&two.top(), &["add", "-A"]);
        does(&two.top(), &["commit", "-q", "-m", "first"]);
        two
    }

    fn top(&self) -> PathBuf {
        self.here.path().join("my site")
    }

    fn write(&self, path: &str, text: impl AsRef<[u8]>) {
        write(&self.top(), path, text);
    }

    fn folder(&self) -> Folder {
        Folder::of(&self.top(), None).expect("folder")
    }

    /// Run something there. Returns whether it succeeded, and what it printed.
    fn runs(&self, command: &str, input: &[u8]) -> (bool, Vec<u8>) {
        let mut child = Command::new("sh")
            .args(["-c", &format!("{SCRIPT}\n{command}")])
            .env("HOME", self.there.path())
            .current_dir(self.there.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("shell");
        let mut stdin = child.stdin.take().expect("input");
        let input = input.to_vec();
        let writes = std::thread::spawn(move || stdin.write_all(&input));
        let output = child.wait_with_output().expect("ran");
        // It may not want all of it.
        let _ = writes.join().expect("written");
        (output.status.success(), output.stdout)
    }

    /// Bring the machine to the folder's state. Returns the working copy, and how much was sent.
    fn sent(&self, state: &State, known: Option<&str>) -> (PathBuf, usize) {
        let (command, input) = self.folder().put(state, known).expect("packed");
        let (done, told) = self.runs(&command, &input);
        let told = String::from_utf8(told).expect("text");
        assert!(done, "{told}");
        let at = told.trim_end().strip_prefix("at ").expect("a directory");
        (PathBuf::from(at), input.len())
    }

    fn take(&self) -> State {
        self.folder().take(&Also::default()).expect("taken")
    }
}

fn write(top: &Path, path: &str, text: impl AsRef<[u8]>) {
    let path = top.join(path);
    fs::create_dir_all(path.parent().expect("directory")).expect("directory");
    fs::write(path, text).expect("written");
}

fn has(top: &Path, path: &str) -> Option<String> {
    let bytes = fs::read(top.join(path)).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// What Git says in a directory.
fn says(directory: &Path, words: &[&str]) -> String {
    String::from_utf8(reads(directory, words).expect("git")).expect("text")
}

#[test]
fn a_machine_gets_the_folder_as_it_is_and_then_only_what_changed() {
    let two = Two::new();
    let top = two.top();
    two.write("kept", "changed\r\n");
    two.write("new/über $x", [0, 255, b'\n']);
    two.write("built/large", "not sent");
    two.write("run", "#!/bin/sh\n");
    let runs = fs::Permissions::from_mode(0o755);
    fs::set_permissions(top.join("run"), runs).expect("mode");
    symlink("kept", top.join("link")).expect("link");
    // Nothing of what the user has Git do with files happens to them.
    two.write(".gitattributes", "* text=auto eol=crlf filter=fails\n");
    does(&top, &["config", "filter.fails.clean", "false"]);
    does(&top, &["config", "filter.fails.required", "true"]);
    let bulk: Vec<_> = (0..40_000).map(|each| each.to_string()).collect();
    let bulk = bulk.join("\n");
    two.write("bulk", &bulk);
    let index = fs::read(top.join(".git/index")).expect("index");
    let refs = says(&top, &["for-each-ref"]);
    let objects = says(&top, &["count-objects", "-v"]);

    let first = two.take();
    assert_eq!(first.held_back, Vec::<String>::new());
    let (there, all) = two.sent(&first, None);
    assert_eq!(there.file_name(), Some(OsStr::new("my-site")));
    assert_eq!(has(&there, "kept").as_deref(), Some("changed\r\n"));
    let bytes = fs::read(there.join("new/über $x")).expect("sent");
    assert_eq!(bytes, [0, 255, b'\n']);
    assert_eq!(has(&there, "bulk"), Some(bulk));
    assert_eq!(has(&there, "built/large"), None);
    let to = fs::read_link(there.join("link")).expect("link");
    assert_eq!(to, Path::new("kept"));
    let mode = |path| {
        fs::metadata(there.join(path))
            .expect("there")
            .permissions()
            .mode()
    };
    assert_eq!(mode("run") & 0o100, 0o100);
    // Only the user reads it, there and here.
    assert_eq!(mode("run") & 0o077, 0);
    let store = fs::metadata(two.folder().store).expect("store");
    assert_eq!(store.permissions().mode() & 0o077, 0);
    // Whoever asks Git there gets the same answers.
    let head = ["rev-parse", "HEAD"];
    assert_eq!(says(&there, &head), says(&top, &head));
    assert_eq!(says(&there, &["branch", "--show-current"]), "main\n");

    // What was built there stays, and only the difference is sent.
    write(&there, "built/there", "slow");
    let before = fs::metadata(there.join("bulk")).expect("there").modified();
    two.write("kept", "again\n");
    fs::remove_file(top.join("run")).expect("removed");
    let second = two.take();
    let (_, less) = two.sent(&second, Some(&first.id));
    assert!(less < 3000 && less < all / 10, "{less} of {all}");
    assert_eq!(has(&there, "kept").as_deref(), Some("again\n"));
    assert_eq!(has(&there, "run"), None);
    assert_eq!(has(&there, "built/there").as_deref(), Some("slow"));
    let after = fs::metadata(there.join("bulk")).expect("there").modified();
    assert_eq!(before.expect("time"), after.expect("time"));
    // The same content is the same state.
    assert_eq!(two.take().id, second.id);

    // The user's repository is as it was.
    assert_eq!(fs::read(top.join(".git/index")).expect("index"), index);
    assert_eq!(says(&top, &["for-each-ref"]), refs);
    assert_eq!(says(&top, &["count-objects", "-v"]), objects);
}

#[test]
fn a_machine_that_lacks_the_known_state_says_so() {
    let two = Two::new();
    let first = two.take();
    let folder = two.folder();
    assert_eq!(folder.known("box"), None);
    folder.note("box", Some(&first.id)).expect("noted");
    assert_eq!(folder.known("box").as_deref(), Some(&*first.id));
    two.write("kept", "two\n");
    let second = folder.take(&Also::default()).expect("taken");
    let (command, input) = folder.put(&second, Some(&first.id)).expect("packed");
    drop(folder);
    assert_eq!(two.runs(&command, &input), (false, b"needs\n".to_vec()));
    let (there, _) = two.sent(&second, None);
    assert_eq!(has(&there, "kept").as_deref(), Some("two\n"));
    let folder = two.folder();
    folder.note("box", None).expect("noted");
    assert_eq!(folder.known("box"), None);
}

#[test]
fn what_may_be_secret_or_too_much_stays_here() {
    let two = Two::new();
    let top = two.top();
    does(&top, &["init", "-q", "other"]);
    two.write("other/file", "of another repository");
    for path in [".env", "deep/.env.local", "deep/server.PEM", ".env.example"] {
        two.write(path, "x");
    }
    // One that Git knows is no secret.
    two.write("test.key", "x");
    does(&top, &["add", "test.key"]);
    two.write("built/wanted", "x");
    let outside = tempfile::tempdir().expect("directory");
    write(outside.path(), "file", "x");
    symlink(outside.path(), top.join("away")).expect("link");

    let state = two.take();
    let held = [".env", "deep/.env.local", "deep/server.PEM", "other/"];
    assert_eq!(state.held_back, held);
    let (there, _) = two.sent(&state, None);
    for path in held {
        assert!(!there.join(path).exists(), "{path}");
    }
    for path in [".env.example", "test.key"] {
        assert!(there.join(path).exists(), "{path}");
    }
    assert!(
        fs::symlink_metadata(there.join("away"))
            .expect("link")
            .is_symlink()
    );

    let also = Also {
        paths: vec![".env".to_owned(), "built/wanted".to_owned()],
        large: false,
    };
    let with = two.folder().take(&also).expect("taken");
    assert_eq!(with.held_back, held[1..]);
    let (there, _) = two.sent(&with, Some(&state.id));
    assert!(there.join(".env").exists() && there.join("built/wanted").exists());

    let large = fs::File::create(top.join("disk.img")).expect("file");
    large.set_len(MOST_NEW + 1).expect("size");
    let error = two.folder().take(&Also::default()).expect_err("too large");
    assert!(
        error.contains("disk.img") && error.contains("--large"),
        "{error}"
    );
    let error = Folder::of(outside.path(), None).expect_err("no repository");
    assert!(error.contains("in no Git checkout"), "{error}");
}

#[test]
fn a_submodule_is_a_part_of_the_folder() {
    let two = Two::new();
    let of = tempfile::tempdir().expect("directory");
    does(of.path(), &["init", "-q"]);
    write(of.path(), "inner", "one");
    does(of.path(), &["add", "-A"]);
    does(of.path(), &["commit", "-q", "-m", "first"]);
    let from = of.path().to_str().expect("text");
    let add = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        from,
        "part",
    ];
    does(&two.top(), &add);
    two.write("part/inner", "two");
    two.write("part/new", "three");
    let state = two.take();
    assert_eq!(state.held_back, Vec::<String>::new());
    let (there, _) = two.sent(&state, None);
    assert_eq!(has(&there, "part/inner").as_deref(), Some("two"));
    assert_eq!(has(&there, "part/new").as_deref(), Some("three"));
}

#[test]
fn what_changed_there_comes_back_without_replacing_what_changed_here() {
    let two = Two::new();
    for path in ["formatted", "both", "same", "gone"] {
        two.write(path, "before\n");
    }
    // Only the user's own rules ignore this, and the machine knows them.
    two.write(".git/info/exclude", "*.log");
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    for path in [
        "formatted",
        "both",
        "same",
        "new/made",
        "built/there",
        "a.log",
    ] {
        write(&there, path, "after\n");
    }
    let runs = fs::Permissions::from_mode(0o700);
    fs::set_permissions(there.join("new/made"), runs).expect("mode");
    fs::remove_file(there.join("gone")).expect("removed");
    let place = two.folder().place;
    let (done, told) = two.runs(&format!("note_state {place} {} run", state.id), b"");
    assert!(done);
    let (after, changed) = noted(&String::from_utf8(told).expect("text")).expect("read");
    let differs: BTreeSet<_> = changed.iter().map(|one| &*one.path).collect();
    let wanted = ["both", "formatted", "gone", "new/made", "same"];
    assert_eq!(differs, wanted.into());

    // Meanwhile somebody works here.
    two.write("both", "mine\n");
    two.write("same", "after\n");
    let (done, pack) = two.runs(&format!("pack_state {place} {} {after}", state.id), b"");
    assert!(done);
    let brought = two.folder().bring(&changed, &pack, "run").expect("brought");
    assert_eq!(brought.written, ["gone", "formatted", "new/made"]);
    let top = two.top();
    assert_eq!(has(&top, "formatted").as_deref(), Some("after\n"));
    assert_eq!(has(&top, "both").as_deref(), Some("mine\n"));
    assert_eq!(has(&top, "gone"), None);
    let made = fs::metadata(top.join("new/made")).expect("made");
    assert_eq!(made.permissions().mode() & 0o100, 0o100);
    let conflicts: Vec<_> = brought.conflicts.iter().collect();
    let [(path, other)] = conflicts[..] else {
        panic!("{conflicts:?}");
    };
    assert_eq!(
        (
            &**path,
            has(Path::new("/"), other.to_str().expect("text")).as_deref()
        ),
        ("both", Some("after\n"))
    );
}

#[test]
fn a_machine_cannot_write_elsewhere() {
    let two = Two::new();
    let outside = tempfile::tempdir().expect("directory");
    symlink(outside.path(), two.top().join("away")).expect("link");
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    write(&there, "evil", "x");
    let place = two.folder().place;
    let (_, told) = two.runs(&format!("note_state {place} {} run", state.id), b"");
    let (after, changed) = noted(&String::from_utf8(told).expect("text")).expect("read");
    let (_, pack) = two.runs(&format!("pack_state {place} {} {after}", state.id), b"");
    for path in [
        "../evil",
        ".git/hooks/pre-commit",
        "a/.GIT/config",
        "/evil",
        "",
    ] {
        let mut changed = changed.clone();
        path.clone_into(&mut changed[0].path);
        assert!(
            two.folder().bring(&changed, &pack, "run").is_err(),
            "{path}"
        );
    }
    let mut changed = changed;
    "away/evil".clone_into(&mut changed[0].path);
    let brought = two.folder().bring(&changed, &pack, "run").expect("brought");
    assert_eq!(brought.conflicts.len(), 1);
    assert_eq!(fs::read_dir(outside.path()).expect("read").count(), 0);
}

#[test]
fn what_the_repository_dropped_is_sent_again() {
    let two = Two::new();
    let first = two.take();
    two.sent(&first, None);
    // The content of the known state was only in a commit that is gone since.
    does(
        &two.top(),
        &["commit", "-q", "--amend", "--allow-empty", "-m", "other"],
    );
    two.write("kept", "two\n");
    does(
        &two.top(),
        &["commit", "-q", "-a", "--amend", "-m", "other"],
    );
    does(&two.top(), &["reflog", "expire", "--expire=now", "--all"]);
    does(&two.top(), &["gc", "-q", "--prune=now"]);
    let second = two.take();
    let (there, _) = two.sent(&second, Some(&first.id));
    assert_eq!(has(&there, "kept").as_deref(), Some("two\n"));
}
