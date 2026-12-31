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
            .args(["-c", &script(command)])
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

    fn put(&self, state: &State, known: Option<&str>, anew: bool) -> (String, Vec<u8>) {
        let mut put = self.folder().put(state, known, anew).expect("packed");
        put.pack.read_to_end(&mut put.first).expect("read");
        (put.command, put.first)
    }

    /// Bring the machine to the folder's state. Returns the working copy, and how much was sent.
    fn sent(&self, state: &State, known: Option<&str>) -> (PathBuf, usize) {
        let (command, input) = self.put(state, known, false);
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

fn file(content: &[u8]) -> fs::File {
    let mut file = tempfile::tempfile().expect("file");
    file.write_all(content).expect("written");
    file.rewind().expect("begin");
    file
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
    drop(folder);
    let (command, input) = two.put(&second, Some(&first.id), false);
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
    let error = two
        .folder()
        .take(&Also::default())
        .expect_err("too large")
        .to_string();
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

/// What a machine tells of its folder now, and what it sends of that.
fn note(two: &Two, state: &State) -> (Noted, Vec<u8>) {
    let place = two.folder().place;
    let (done, told) = two.runs(&format!("note_state {place} {} run", state.id), b"");
    let told = String::from_utf8(told).expect("text");
    assert!(done, "{told}");
    let noted = noted(&told).expect("read");
    let (done, pack) = two.runs(
        &format!("pack_state {place} {} {}", state.id, noted.state),
        b"",
    );
    assert!(done);
    let pack = pack.strip_prefix(b"pack\n").expect("a pack");
    (noted, pack.to_vec())
}

fn bring(two: &Two, state: &State) -> Brought {
    let (noted, pack) = note(two, state);
    let brought = two
        .folder()
        .bring(&state.id, &noted.state, file(&pack), false, None);
    let brought = brought.expect("brought");
    assert_eq!(brought.failed, BTreeMap::new());
    brought
}

fn permissions(top: &Path, path: &str) -> u32 {
    let file = fs::metadata(top.join(path)).expect("there");
    file.permissions().mode() & 0o777
}

fn permit(top: &Path, path: &str, mode: u32) {
    fs::set_permissions(top.join(path), fs::Permissions::from_mode(mode)).expect("mode");
}

/// All that begins with this in the folder, such as what was left of writing.
fn left(top: &Path, begins: &str) -> usize {
    let all = fs::read_dir(top).expect("read").flatten();
    all.filter(|one| one.file_name().to_string_lossy().starts_with(begins))
        .count()
}

#[test]
fn what_changed_there_comes_back_without_replacing_what_changed_here() {
    let two = Two::new();
    let top = two.top();
    for path in [
        "formatted",
        "both",
        "same",
        "gone",
        "alone/gone",
        "gone-both",
    ] {
        two.write(path, "before\n");
    }
    permit(&top, "formatted", 0o600);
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
    permit(&there, "new/made", 0o700);
    for path in ["gone", "alone/gone", "gone-both"] {
        fs::remove_file(there.join(path)).expect("removed");
    }
    // Repositories stay there, with commits or without.
    does(&there, &["init", "-q", "nested"]);
    write(&there, "nested/file", "x");

    let (noted, _) = note(&two, &state);
    let differs: Vec<_> = noted.changed.iter().map(|one| &*one.path).collect();
    let gone = ["alone/gone", "gone", "gone-both"];
    assert_eq!(
        differs,
        [
            gone[0],
            "both",
            "formatted",
            gone[1],
            gone[2],
            "new/made",
            "same"
        ]
    );
    assert_eq!(noted.left, ["nested/"]);

    // Meanwhile somebody works here.
    two.write("both", "mine\n");
    two.write("same", "after\n");
    two.write("gone-both", "mine\n");
    let brought = bring(&two, &state);
    assert_eq!(
        brought.written,
        ["alone/gone", "gone", "formatted", "new/made"]
    );
    assert_eq!(has(&top, "formatted").as_deref(), Some("after\n"));
    assert_eq!(permissions(&top, "formatted"), 0o600);
    assert_eq!(has(&top, "both").as_deref(), Some("mine\n"));
    assert_eq!(has(&top, "gone-both").as_deref(), Some("mine\n"));
    assert!(!top.join("gone").exists() && !top.join("alone").exists());
    assert_eq!(permissions(&top, "new/made") & 0o100, 0o100);
    assert_eq!(left(&top, ".bcode-"), 0);
    let conflicts: Vec<_> = brought.conflicts.iter().collect();
    let [(both, Some(other)), (gone, None)] = conflicts[..] else {
        panic!("{conflicts:?}");
    };
    assert_eq!([&**both, gone], ["both", "gone-both"]);
    assert_eq!(fs::read(other).expect("kept"), b"after\n");

    // A second time, there is nothing left to do.
    let again = bring(&two, &state);
    assert_eq!((again.written.len(), again.conflicts.len()), (0, 2));
}

#[test]
fn a_folder_with_rules_for_git_comes_back() {
    let two = Two::new();
    two.write(".gitattributes", "* text=auto\n");
    two.write("below/file", "before\n");
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    write(&there, "below/file", "after\n");
    assert_eq!(bring(&two, &state).written, ["below/file"]);
    write(&there, "below/.gitattributes", "*.md text\n");
    write(&there, ".gitattributes", "* -text\n");
    let brought = bring(&two, &state);
    assert_eq!(brought.written, [".gitattributes", "below/.gitattributes"]);
}

#[test]
fn what_is_too_large_comes_back_only_when_asked_for() {
    let two = Two::new();
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    // One content under many names is sent once.
    let content = "0".repeat(30 << 20);
    for name in 0..8 {
        write(&there, &format!("large/{name}"), &content);
    }
    let (noted, pack) = note(&two, &state);
    assert!(pack.len() < 1 << 20);
    let folder = two.folder();
    let error = folder.bring(&state.id, &noted.state, file(&pack), false, None);
    let error = error.expect_err("too large").to_string();
    assert!(
        error.contains("240 MB") && error.contains("30 MB  large/7"),
        "{error}"
    );
    assert!(!two.top().join("large").exists());
    let brought = folder
        .bring(&state.id, &noted.state, file(&pack), true, None)
        .expect("brought");
    assert_eq!(brought.written.len(), 8);
}

#[test]
fn what_cannot_be_removed_stays_as_it_was() {
    let two = Two::new();
    two.write("gone", "x");
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    fs::remove_file(there.join("gone")).expect("removed");
    let (noted, pack) = note(&two, &state);
    let folder = two.folder();
    let place = folder.top.join("gone");
    let changed = Changed {
        path: "gone".to_owned(),
        before: noted.changed[0].before.clone(),
        after: noted.changed[0].after.clone(),
    };
    // It is a directory by the time that it is moved.
    fs::remove_file(&place).expect("removed");
    write(&two.top(), "gone/mine", "x");
    assert!(matches!(
        folder.replace(&changed, None),
        Ok(Replaced::Differs)
    ));
    assert_eq!(has(&two.top(), "gone/mine").as_deref(), Some("x"));
    let brought = folder
        .bring(&state.id, &noted.state, file(&pack), false, None)
        .expect("brought");
    assert_eq!(brought.conflicts.len(), 1);
    assert_eq!(left(&two.top(), ".bcode-"), 0);
}

#[test]
fn a_name_that_not_all_take_for_one_stops_no_other() {
    let two = Two::new();
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    write(&there, "one\\two", "x");
    write(&there, "three", "x");
    let (noted, pack) = note(&two, &state);
    let brought = two
        .folder()
        .bring(&state.id, &noted.state, file(&pack), false, None)
        .expect("brought");
    assert_eq!(brought.written, ["three"]);
    assert_eq!(brought.failed.keys().collect::<Vec<_>>(), ["one\\two"]);
    assert!(!two.top().join("one\\two").exists());
}

#[test]
fn a_state_is_kept_by_its_name_for_a_while() {
    let two = Two::new();
    let first = two.take();
    let name = two.folder().keep(&first).expect("kept");
    two.write("kept", "two\n");
    let second = two.take();
    let other = two.folder().keep(&second).expect("kept");
    assert_ne!(name, other);
    let (folder, state) = Folder::begin_with(&name, None).expect("known");
    assert_eq!(
        (folder.top().file_name(), &state),
        (two.top().file_name(), &first)
    );
    drop(folder);
    // One that nobody used for long goes, and leaves the others.
    let old = std::time::SystemTime::now() - KEPT - Duration::from_hours(1);
    let folder = two.folder();
    let file = fs::File::open(folder.kept_file(&first.id)).expect("file");
    file.set_modified(old).expect("time");
    folder.keep(&second).expect("kept");
    drop(folder);
    assert!(Folder::begin_with(&name, None).is_err());
    assert!(Folder::begin_with(&other, None).is_ok());
    for wrong in ["", "x", "../..-x", &name[..20]] {
        assert!(Folder::begin_with(wrong, None).is_err(), "{wrong}");
    }
}

#[test]
fn only_the_named_files_come_back() {
    let two = Two::new();
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    write(&there, "one", "x");
    write(&there, "two", "x");
    let (noted, pack) = note(&two, &state);
    let only = BTreeSet::from(["two".to_owned(), "three".to_owned()]);
    let brought = two
        .folder()
        .bring(&state.id, &noted.state, file(&pack), false, Some(&only));
    assert_eq!(brought.expect("brought").written, ["two"]);
}

#[test]
fn what_a_killed_process_left_goes() {
    let two = Two::new();
    two.take();
    let left = two.folder().store.join("received-x/objects");
    fs::create_dir_all(&left).expect("directory");
    drop(two.folder());
    assert!(!left.exists());
}

#[test]
fn a_file_and_a_directory_take_the_place_of_each_other() {
    let two = Two::new();
    for path in ["file", "directory/a", "used/a", "mine"] {
        two.write(path, "before");
    }
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    for path in ["directory", "used"] {
        fs::remove_dir_all(there.join(path)).expect("removed");
        write(&there, path, "a file");
    }
    for path in ["file", "mine"] {
        fs::remove_file(there.join(path)).expect("removed");
        write(&there, &format!("{path}/in"), "in a directory");
    }
    two.write("used/other", "mine");
    two.write("mine", "changed");
    let brought = bring(&two, &state);
    let top = two.top();
    assert_eq!(has(&top, "directory").as_deref(), Some("a file"));
    assert_eq!(has(&top, "file/in").as_deref(), Some("in a directory"));
    assert_eq!(has(&top, "used/other").as_deref(), Some("mine"));
    assert_eq!(has(&top, "mine").as_deref(), Some("changed"));
    let conflicts: Vec<_> = brought.conflicts.keys().collect();
    assert_eq!(conflicts, ["mine", "mine/in", "used"]);
}

#[test]
fn a_link_from_a_machine_leads_nowhere() {
    let two = Two::new();
    let outside = tempfile::tempdir().expect("directory");
    let to = outside.path().to_str().expect("text");
    symlink(to, two.top().join("away")).expect("link");
    two.write("mine", "before");
    two.write("within/file", "before");
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    // A file is where the link was, and links where files were.
    fs::remove_file(there.join("away")).expect("removed");
    write(&there, "away/evil", "x");
    fs::remove_file(there.join("mine")).expect("removed");
    symlink(to, there.join("mine")).expect("link");
    write(&there, "within/file", "after");
    // Here, the user changed one, and has a link to another place now.
    two.write("mine", "changed");
    fs::remove_dir_all(two.top().join("within")).expect("removed");
    write(outside.path(), "file", "before");
    symlink(to, two.top().join("within")).expect("link");
    let brought = bring(&two, &state);
    assert_eq!(brought.written, ["away", "away/evil"]);
    let link = brought.conflicts["mine"].as_deref().expect("kept");
    assert!(!link.is_symlink());
    assert_eq!(fs::read(link).expect("kept"), to.as_bytes());
    assert!(brought.conflicts.contains_key("within/file"));
    assert_eq!(has(outside.path(), "file").as_deref(), Some("before"));
    assert_eq!(fs::read_dir(outside.path()).expect("read").count(), 1);
}

#[test]
fn a_machine_that_lies_changes_nothing() {
    let two = Two::new();
    two.write("secret/.env", "password");
    let known: Vec<_> = (0..9000).map(|each| each.to_string()).collect();
    let known = known.join(" ");
    two.write("known", &known);
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    let top = two.top();
    // Objects of the user's repository that no state has.
    let object = |words: &[&str], input: &[u8]| {
        let mut command = Command::new("git");
        command.arg("-C").arg(&top).args(words);
        line(git(&mut command, input).expect("git")).expect("object")
    };
    let secret = object(&["hash-object", "-w", "--stdin"], b"password");
    let at = there.parent().expect("directory").join("git");
    let at = at.to_str().expect("text");
    let made = |words: &[&str], input: &str| {
        let mut command = Command::new("git");
        command.args(["--git-dir", at]).args(words);
        for who in ["AUTHOR", "COMMITTER"] {
            command.env(format!("GIT_{who}_NAME"), "a");
            command.env(format!("GIT_{who}_EMAIL"), "a@example.com");
        }
        git(&mut command, input.as_bytes()).expect("git")
    };
    let made_line = |words: &[&str], input: &str| line(made(words, input)).expect("object");
    let evil = made_line(&["hash-object", "-w", "--stdin"], "evil");
    let within = made_line(
        &["mktree"],
        &format!("100644 blob {evil}\tauthorized_keys\n"),
    );
    let zero = "\u{200c}";
    let before = says(&top, &["status", "--porcelain", "--ignored"]);
    let inside = format!("040000 tree {within}");
    for (entries, reason) in [
        (format!("{inside}\t.git"), "hasDotgit"),
        (format!("{inside}\t.GIT"), "hasDotgit"),
        (format!("{inside}\tgit~1"), "hasDotgit"),
        (format!("{inside}\t.g{zero}it"), "hasDotgit"),
        (format!("{inside}\t.."), "hasDotdot"),
        (format!("100644 blob {evil}\ta\\..\\b"), "no path of a file"),
        (format!("100644 blob {evil}\t.git\\b"), "hasDotgit"),
        (format!("120000 blob {evil}\ta\n{inside}\ta"), "duplicate"),
        (
            format!("160000 commit {}\tmodule", "1".repeat(40)),
            "more than files",
        ),
        (format!("100644 blob {secret}\tfound"), "found was not sent"),
    ] {
        // One that is in order comes with each, and is not written either.
        let entries = format!("100644 blob {evil}\tfirst\n{entries}\n");
        let tree = made_line(&["mktree", "--missing"], &entries);
        let after = made_line(&["commit-tree", &tree, "-m", "x"], "");
        let wants = format!("{after}\n{tree}\n{evil}\n{within}\n");
        let all = made(&["pack-objects", "-q", "--stdout"], &wants);
        let error = two
            .folder()
            .bring(&state.id, &after, file(&all), false, None)
            .expect_err(reason)
            .to_string();
        assert!(error.contains(reason), "{entries}: {error}");
    }
    assert_eq!(says(&top, &["status", "--porcelain", "--ignored"]), before);
    assert!(!top.join("first").exists());

    // Neither is one that builds on something that was not sent.
    write(&there, "known", format!("{known}, and changed"));
    let (noted, pack) = note(&two, &state);
    let child = [
        "commit-tree",
        &format!("{}^{{tree}}", noted.state),
        "-p",
        &state.id,
        "-m",
        "x",
    ];
    let child = made_line(&child, "");
    let wants = format!("{child}\n^{}\n", state.id);
    let thin = made(
        &["pack-objects", "-q", "--revs", "--thin", "--stdout"],
        &wants,
    );
    assert!(thin.len() < pack.len());
    let bring = |after: &str, pack: &[u8]| {
        let folder = two.folder();
        folder.bring(&state.id, after, file(pack), false, None)
    };
    let error = bring(&child, &thin).expect_err("builds on something else");
    assert!(error.to_string().contains("unresolved"), "{error}");
    assert_eq!(bring(&state.id, &pack), Ok(Brought::default()));
    for name in [&*evil, "--output=x"] {
        assert!(bring(name, &pack).is_err(), "{name}");
    }
    assert_eq!(noted_of("160000", &evil), None);
    assert_eq!(noted_of("100644", "../../x"), None);
    assert!(noted_of("100644", &evil).is_some());
}

/// What `note_state` would print of one new file.
fn noted_of(mode: &str, object: &str) -> Option<Noted> {
    use base64::Engine as _;
    let zeros = "0".repeat(40);
    let changed = format!(":000000 {mode} {zeros} {object} A\0file\0");
    let changed = base64::engine::general_purpose::STANDARD.encode(changed);
    noted(&format!("state {zeros}\nchanged {changed}\nleft \n"))
}

#[test]
fn a_file_that_somebody_just_made_is_not_replaced() {
    let two = Two::new();
    two.write("old", "x");
    two.write("new", "mine");
    let [old, new] = ["old", "new"].map(|path| two.top().join(path));
    let error = place_new(&old, &new).expect_err("it is there");
    assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    assert_eq!(has(&two.top(), "new").as_deref(), Some("mine"));
    fs::remove_file(&new).expect("removed");
    place_new(&old, &new).expect("placed");
    assert!(!old.exists() && new.exists());
}

#[test]
fn a_secret_that_is_only_in_the_last_commit_is_named() {
    let two = Two::new();
    two.write("deep/.env", "x");
    does(&two.top(), &["add", "-A"]);
    does(&two.top(), &["commit", "-q", "-m", "second"]);
    assert_eq!(two.take().committed, Vec::<String>::new());
    fs::remove_file(two.top().join("deep/.env")).expect("removed");
    assert_eq!(two.take().committed, ["deep/.env"]);
}

#[test]
fn a_folder_may_have_the_name_of_what_is_beside_it() {
    let here = tempfile::tempdir().expect("directory");
    for (name, wanted) in [
        ("Git", "Git-folder"),
        ("TREE", "TREE-folder"),
        ("...", "-folder"),
    ] {
        let top = here.path().join(name);
        fs::create_dir(&top).expect("directory");
        does(&top, &["init", "-q"]);
        assert_eq!(Folder::of(&top, None).expect("folder").name, wanted);
    }
}

#[test]
fn what_only_a_commit_had_is_stored_again_when_the_repository_dropped_it() {
    let two = Two::new();
    // So the state has a directory of its own, but not the content of its other file.
    two.write("extra", "x");
    two.take();
    does(&two.top(), &["rm", "-q", "--cached", "kept"]);
    does(&two.top(), &["commit", "-q", "--amend", "-m", "other"]);
    does(&two.top(), &["reflog", "expire", "--expire=now", "--all"]);
    does(&two.top(), &["gc", "-q", "--prune=now"]);
    let (there, _) = two.sent(&two.take(), None);
    assert_eq!(has(&there, "kept").as_deref(), Some("one\n"));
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

#[test]
fn sending_all_again_keeps_what_was_not_brought_yet() {
    let two = Two::new();
    let first = two.take();
    let (there, _) = two.sent(&first, None);
    write(&there, "made", "slow");
    let (noted, _) = note(&two, &first);
    two.write("kept", "two\n");
    let second = two.take();
    // Nobody remembers here that the machine has the first one.
    let (there, _) = two.sent(&second, None);
    assert_eq!(has(&there, "kept").as_deref(), Some("two\n"));
    let packs = format!(
        "pack_state {} {} {}",
        two.folder().place,
        first.id,
        noted.state
    );
    let (done, pack) = two.runs(&packs, b"");
    assert!(done);
    let pack = file(&pack);
    let pack = pack_in(pack).expect("read").expect("a pack");
    let brought = two
        .folder()
        .bring(&first.id, &noted.state, pack, false, None);
    assert_eq!(brought.expect("brought").written, ["made"]);

    // What is broken is put aside, not removed.
    let store = there.parent().expect("above").join("git");
    fs::write(store.join("HEAD"), "broken").expect("written");
    let (command, input) = two.put(&second, None, true);
    assert!(two.runs(&command, &input).0);
    let aside = store.with_file_name("git.broken/refs/states/after-run");
    assert!(aside.exists());
    // A second time, that stays, as the new one has nothing of the kind.
    fs::write(store.join("HEAD"), "broken").expect("written");
    assert!(two.runs(&command, &input).0 && aside.exists());
}

#[test]
fn a_pack_is_found_after_what_a_login_says() {
    let said = file(b"welcome, pack\nyour things\npack\nPACKrest");
    let mut pack = pack_in(said).expect("read").expect("a pack");
    let mut rest = String::new();
    pack.read_to_string(&mut rest).expect("read");
    assert_eq!(rest, "PACKrest");
    assert!(pack_in(file(b"pack\n")).expect("read").is_none());
}

#[test]
fn only_states_that_cannot_be_read_are_given_up() {
    use std::os::unix::fs::PermissionsExt as _;
    let two = Two::new();
    let first = two.take();
    let (there, _) = two.sent(&first, None);
    write(&there, "made", "slow");
    let (noted, _) = note(&two, &first);
    two.write("kept", "two\n");
    let second = two.take();
    let store = there.parent().expect("above").join("git");
    let room = |mode| {
        for part in ["objects", "objects/pack"] {
            let mode = fs::Permissions::from_mode(mode);
            fs::set_permissions(store.join(part), mode).expect("set");
        }
    };
    let (command, input) = two.put(&second, None, false);
    // As with a full disk.
    room(0o500);
    let (done, told) = two.runs(&command, &input);
    room(0o700);
    assert!(!done && told.is_empty());
    assert!(two.runs(&command, &input).0);

    fs::write(store.join("HEAD"), "broken").expect("written");
    for pack in fs::read_dir(store.join("objects/pack"))
        .expect("packs")
        .flatten()
    {
        let _ = fs::set_permissions(pack.path(), fs::Permissions::from_mode(0o600));
        fs::write(pack.path(), "broken").expect("written");
    }
    let third = {
        two.write("kept", "three\n");
        two.take()
    };
    let (command, input) = two.put(&third, None, false);
    let (done, told) = two.runs(&command, &input);
    let told = String::from_utf8(told).expect("text");
    assert!(!done && told.contains("broken\n"), "{told}");
    let _ = noted;
}

#[test]
fn what_was_put_aside_can_still_be_brought() {
    let two = Two::new();
    let first = two.take();
    let (there, _) = two.sent(&first, None);
    write(&there, "made", "slow");
    let (noted, _) = note(&two, &first);
    let (command, input) = two.put(&first, None, true);
    assert!(two.runs(&command, &input).0);
    let place = two.folder().place;
    let packs = format!("pack_state {place} {} {}", first.id, noted.state);
    let (done, pack) = two.runs(&packs, b"");
    assert!(done);
    let pack = pack_in(file(&pack)).expect("read").expect("a pack");
    let brought = two
        .folder()
        .bring(&first.id, &noted.state, pack, false, None);
    assert_eq!(brought.expect("brought").written, ["made"]);
    assert!(two.runs(&format!("forget_state {place} run"), b"").0);
    let store = there.parent().expect("above").join("git.broken");
    assert!(!store.join("refs/states/after-run").exists());
}

#[test]
fn one_at_a_time_changes_the_working_copy() {
    let two = Two::new();
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    let busy = there.parent().expect("above").join("busy");
    assert!(busy.symlink_metadata().is_err());
    // Somebody who is gone holds up nobody.
    std::os::unix::fs::symlink("1 somebody else", &busy).expect("linked");
    two.sent(&state, None);

    // The connection of this one broke, and it does not know that yet.
    let (command, input) = two.put(&state, None, false);
    let mut first = Command::new("sh")
        .args(["-c", &script(&command)])
        .env("HOME", two.there.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("shell");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while busy.symlink_metadata().is_err() {
        assert!(std::time::Instant::now() < until, "it does not begin");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::scope(|threads| {
        let second = threads.spawn(|| two.runs(&command, &input));
        std::thread::sleep(std::time::Duration::from_secs(2));
        assert!(!second.is_finished());
        drop(first.stdin.take());
        assert!(!first.wait().expect("ended").success());
        assert!(second.join().expect("ran").0);
    });
    assert!(busy.symlink_metadata().is_err());
}

#[test]
fn a_copy_that_cannot_be_locked_is_given_up_with_a_reason() {
    use std::os::unix::fs::PermissionsExt as _;
    let two = Two::new();
    let state = two.take();
    let (there, _) = two.sent(&state, None);
    let at = there.parent().expect("above");
    fs::set_permissions(at, fs::Permissions::from_mode(0o500)).expect("set");
    let (command, input) = two.put(&state, None, false);
    let since = std::time::Instant::now();
    let (done, told) = two.runs(&format!("({command}) 2>&1"), &input);
    fs::set_permissions(at, fs::Permissions::from_mode(0o700)).expect("set");
    let told = String::from_utf8_lossy(&told).into_owned();
    assert!(!done && told.contains("Permission denied"), "{told}");
    assert!(since.elapsed() < std::time::Duration::from_secs(20));
}

#[test]
fn a_lock_that_was_left_has_one_heir() {
    let two = Two::new();
    let at = two.there.path().join("copy");
    fs::create_dir(&at).expect("directory");
    // Each says when it has it and when not any more.
    let does = "at=$HOME/copy; alone && { echo in >>$HOME/seen; sleep 0.05; echo out >>$HOME/seen; leave; }";
    for _ in 0..8 {
        std::os::unix::fs::symlink("1 somebody else", at.join("busy")).expect("linked");
        std::thread::scope(|threads| {
            for _ in 0..4 {
                threads.spawn(|| assert!(two.runs(does, b"").0));
            }
        });
    }
    let seen = fs::read_to_string(two.there.path().join("seen")).expect("seen");
    assert_eq!(seen, "in\nout\n".repeat(32));
    assert_eq!(fs::read_dir(&at).expect("copy").count(), 0);
}

#[test]
fn a_lock_is_not_taken_from_who_may_still_have_it() {
    let two = Two::new();
    let at = two.there.path().join("copy");
    fs::create_dir(&at).expect("directory");
    let who = format!("{} somebody", std::process::id());
    std::os::unix::fs::symlink(who, at.join("busy")).expect("linked");
    // Nobody can tell processes apart. The one that has it lets go while the other one waits.
    let does = "at=$HOME/copy; which_one() { :; }; sleep() { rm \"$at/busy\"; }; alone; echo \"waited $waited\"";
    assert_eq!(two.runs(does, b""), (true, b"waited 1\n".to_vec()));
}
