//! Taking what Bcode put on a computer that somebody already had off it again, and nothing else.
use super::*;
use crate::{
    claude,
    cli::access_tests::{IDENTIFIES, Owner},
    find::tests::Access,
    fleet::Fleet,
    put::Put,
    sign_ins::{
        consent,
        place::tests::{Agent, Both},
    },
};
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// The computer `desk`, which somebody already had, and those from which it is used.
struct Desk {
    fleet: Fleet,
    here: tempfile::TempDir,
}

/// Bcode on `desk`. It notes what it is asked in `~/asked`.
const BCODE: &str = r#"#!/bin/sh
state="$HOME/.local/state/bcode"
case "$1 $2" in
"--version ") echo bcode v9.9.9 ;;
"session start")
    [ "$3" != --help ] || exit 0
    cat >/dev/null
    echo "{\"session_id\":\"$(cat "$HOME/next")\"}" ;;
"session children")
    echo "children of $3" >>"$HOME/asked"
    cat "$state/children-$3" 2>/dev/null || echo '{"children":[],"next_after":null}' ;;
"session delete")
    [ -e "$state/sessions/$3" ] && rm "$state/sessions/$3" ;;
"session list") ls "$state/sessions" ;;
AUTH*) echo '{}' ;;
esac
"#;

impl Desk {
    fn new() -> Self {
        let mut fleet = Fleet::new(["desk"]);
        fleet.fake.access = Access::OwnShared;
        fleet.fake.against = Some(Ok(None));
        let desk = Self {
            fleet,
            here: tempfile::tempdir().expect("here"),
        };
        // Only what is put there is found, and nothing of the computer that runs the test.
        desk.write(
            ".profile",
            "PATH=\"$HOME/bin:/usr/bin:/bin\"; export PATH\n",
        );
        desk.has_bcode();
        desk.from("mine");
        desk
    }

    /// Its owner has a Bcode.
    fn has_bcode(&self) {
        let does = BCODE.replace("AUTH*) echo '{}' ;;\n", IDENTIFIES);
        self.fleet.program("desk", "bcode", &does);
    }

    /// What follows is done from the computer of this name.
    fn from(&self, computer: &str) {
        record::use_directory(self.here.path().join(computer));
    }

    fn home(&self) -> PathBuf {
        self.fleet.home("desk")
    }

    fn write(&self, file: &str, text: &str) {
        if let Some(above) = self.home().join(file).parent() {
            std::fs::create_dir_all(above).expect("directory");
        }
        self.fleet.write("desk", file, text);
    }

    fn read(&self, file: &str) -> Option<String> {
        std::fs::read_to_string(self.home().join(file)).ok()
    }

    fn has(&self, file: &str) -> bool {
        self.home().join(file).symlink_metadata().is_ok()
    }

    /// Everything there: directories, links, and files with their text and mode. Not the stand-in's
    /// own notes.
    fn all(&self) -> BTreeMap<String, String> {
        fn add(home: &Path, directory: &Path, all: &mut BTreeMap<String, String>) {
            for entry in std::fs::read_dir(directory).expect("directory") {
                let path = entry.expect("entry").path();
                let name = path.strip_prefix(home).expect("below").display();
                let metadata = path.symlink_metadata().expect("metadata");
                let what = if metadata.is_dir() {
                    add(home, &path, all);
                    "directory".to_owned()
                } else if metadata.is_symlink() {
                    format!("-> {}", std::fs::read_link(&path).expect("link").display())
                } else {
                    let text = std::fs::read(&path).unwrap_or_default();
                    let mode = metadata.permissions().mode() & 0o777;
                    format!("{mode:o} {}", String::from_utf8_lossy(&text))
                };
                all.insert(name.to_string(), what);
            }
        }
        let mut all = BTreeMap::new();
        add(&self.home(), &self.home(), &mut all);
        for own in ["asked", "connected", "next"] {
            all.remove(own);
        }
        all
    }

    /// Run a command from here, with an agent that is signed in here.
    async fn does(&self, settings: &str, words: &[&str]) -> Result<(), String> {
        let agent = Agent::default();
        let both = Both::new(&agent, &self.fleet);
        let words = std::iter::once("machine").chain(words.iter().copied());
        let command = Cli::try_parse_from(words).expect("words").command;
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let settings = Settings::of(settings);
        let command = command.expect("command");
        run_with(&client, &both.providers(), &settings, command)
            .await
            .map(drop)
    }

    async fn set_up(&self, settings: &str) {
        let done = self.does(settings, &["setup", "desk", "--yes"]).await;
        assert_eq!(done, Ok(()));
    }

    /// Clear it, and say `yes` to what is asked. Returns the questions.
    async fn clears(
        &self,
        settings: &str,
        sessions: bool,
        yes: impl Fn(&str) -> bool + Sync,
    ) -> (Result<(), String>, Vec<String>) {
        let (done, asked, _) = self.clears_telling(settings, sessions, yes).await;
        (done.map(drop), asked)
    }

    /// The same, with the last line and all others that were told.
    async fn clears_telling(
        &self,
        settings: &str,
        sessions: bool,
        yes: impl Fn(&str) -> bool + Sync,
    ) -> (Result<Option<String>, String>, Vec<String>, String) {
        let agent = Agent::default();
        let both = Both::new(&agent, &self.fleet);
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let options = clear::Clear {
            name: "desk".to_owned(),
            sessions,
            yes: true,
        };
        let asked = Mutex::new(Vec::new());
        let ask = |question: &str| {
            asked.lock().expect("asked").push(question.to_owned());
            Ok(yes(question))
        };
        let settings = Settings::of(settings);
        let told = Mutex::new(String::new());
        let tell = |line: &str| {
            let mut told = told.lock().expect("told");
            told.push_str(line);
            told.push('\n');
        };
        let providers = both.providers();
        let done = clear::clear_with(&client, &providers, &settings, options, (ask, tell)).await;
        let asked = asked.into_inner().expect("asked");
        (done, asked, told.into_inner().expect("told"))
    }

    async fn is_cleared(&self, settings: &str) {
        let (done, asked) = self.clears(settings, false, |_| false).await;
        assert_eq!((done, asked), (Ok(()), Vec::new()));
        assert!(!record::is_known("one", "desk"));
    }

    /// Run a part of the library there, as from this computer.
    async fn library(&self, part: &str, input: &[u8]) {
        let fakes = self.fleet.fakes();
        let providers = fakes.providers();
        let provider = providers.named("one").await.expect("provider");
        let machine = crate::find::tests::machine("desk", "desk");
        let put = Put::on(provider, &machine).expect("here").expect("put");
        let script = format!("{}{part}", put.begins());
        let done = setup::remote(provider, &machine, &setup::login(&script), input).await;
        done.expect("a part of the library");
    }
}

/// Git's settings, a credential in a file and a variable, and Bcode's settings.
fn settings(desk: &Desk) -> String {
    let layer = desk.here.path().join("layer.toml");
    std::fs::write(&layer, "[tui]\n").expect("layer");
    format!(
        r#"
        [providers.one]
        config = ["{}"]
        git = {{ name = "Ada" }}
        [providers.one.credentials.npm]
        from = {{ command = "echo npm-secret" }}
        to = {{ file = "~/.npm/token", env = "NPM" }}
        "#,
        layer.display()
    )
}

const TOKEN_THERE: &str = r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN":"its own"}}"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_cleared_computer_is_as_it_was() {
    for has_own in [true, false] {
        let desk = Desk::new();
        let settings = settings(&desk);
        if has_own {
            desk.write(".gitconfig", "[user]\n\tname = Bo\n");
            desk.write(".bash_profile", "export OWN=1");
            desk.write(".config/bcode/bcode.toml", "# mine\n");
            desk.write(".npm/token", "another one\n");
            desk.write(".claude/settings.json", TOKEN_THERE);
        }
        let before = desk.all();
        desk.set_up(&settings).await;
        assert_eq!(desk.read(".npm/token").as_deref(), Some("npm-secret"));
        for file in [".gitconfig", ".profile"] {
            assert!(
                desk.read(file)
                    .is_some_and(|it| it.contains("bcode/machine"))
            );
        }
        // Again, and with less, as over the years.
        desk.set_up(&settings).await;
        desk.is_cleared(&settings).await;
        assert_eq!(desk.all(), before);
        let again = desk.clears(&settings, false, |_| true).await.0;
        assert!(again.expect_err("nothing").contains("nothing was put"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_not_put_there_any_more_comes_back_at_once() {
    let desk = Desk::new();
    desk.write(".npm/token", "another one\n");
    let before = desk.all();
    desk.set_up(&settings(&desk)).await;
    desk.set_up("providers.one.git = { name = \"Ada\" }").await;
    assert_eq!(desk.read(".npm/token").as_deref(), Some("another one\n"));
    assert!(!desk.has(".config/bcode/bcode.toml"));
    desk.is_cleared("").await;
    assert_eq!(desk.all(), before);
}

/// Case 1.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_of_the_owner_that_is_equal_to_the_copied_one_stays() {
    let desk = Desk::new();
    let settings = settings(&desk);
    desk.write(".npm/token", "npm-secret");
    desk.write(".config/bcode/bcode.toml", "[tui]\n");
    desk.write("same", "same");
    desk.write("other", "the owner's");
    let before = desk.all();
    desk.set_up(&settings).await;
    let copied = tempfile::tempdir().expect("directory");
    for (file, text) in [("same", "same"), ("other", "copied"), ("new", "copied")] {
        std::fs::write(copied.path().join(file), text).expect("file");
    }
    let files = ["same", "other", "new"];
    let archive = setup::archive(copied.path(), &files).await;
    desk.library("put_home_files", &archive.expect("archive"))
        .await;
    assert_eq!(desk.read("other").as_deref(), Some("copied"));
    assert!(desk.has("new"));
    desk.is_cleared(&settings).await;
    assert_eq!(desk.all(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_owner_changed_since_stays() {
    let desk = Desk::new();
    let settings = settings(&desk);
    desk.write(".npm/token", "another one\n");
    desk.set_up(&settings).await;
    desk.write(".npm/token", "npm-secret and more");
    desk.write(".config/bcode/bcode.toml", "[tui]\n# mine now\n");
    let git = desk.read(".gitconfig").expect("settings of Git");
    // Git adds to the section that is the last of its name.
    desk.write(
        ".gitconfig",
        &format!("{git}\tpath = ~/own\n[user]\n\tname = Bo\n"),
    );
    let profile = desk.read(".profile").expect("profile");
    desk.write(".profile", &format!("{profile}export OWN=1\n"));
    let (done, _, told) = desk.clears_telling(&settings, false, |_| false).await;
    // The credential is still in what the owner made of its file.
    assert_eq!(done, Ok(None));
    let holds = "still with a credential from here";
    assert!(
        told.lines()
            .any(|line| line.contains(holds) && line.contains("/.npm/token")),
        "{told}"
    );
    let read = |file: &str| desk.read(file).unwrap_or_default();
    assert_eq!(read(".npm/token"), "npm-secret and more");
    assert_eq!(read(".npm/token.before-bcode"), "another one\n");
    assert_eq!(read(".config/bcode/bcode.toml"), "[tui]\n# mine now\n");
    assert_eq!(
        read(".gitconfig"),
        "[include]\n\tpath = ~/own\n[user]\n\tname = Bo\n"
    );
    assert_eq!(
        read(".profile"),
        "PATH=\"$HOME/bin:/usr/bin:/bin\"; export PATH\nexport OWN=1\n"
    );
    let there = desk.all();
    assert!(
        !there.contains_key(".config/bcode/machine/credentials"),
        "{there:#?}"
    );
    let (done, _, told) = desk.clears_telling(&settings, false, |_| false).await;
    assert_eq!(done, Ok(None));
    assert!(told.contains(holds), "{told}");
    assert_eq!(desk.all(), there);
    desk.write(".npm/token", "another one\nand more\n");
    let (done, ..) = desk.clears_telling(&settings, false, |_| false).await;
    assert!(done.is_ok_and(|last| last.is_some()));
    assert!(!desk.has(".config/bcode/machine"));
}

/// Case 2.
#[tokio::test(flavor = "multi_thread")]
async fn the_owners_sign_in_of_claude_code_stays_when_another_is_brokered() {
    let desk = Desk::new();
    let owner = Owner::new();
    let github = owner
        .settings()
        .replace("claude = \"team\"", "github = \"team\"");
    let settings = format!("providers.one.github = \"broker\"\n{github}");
    desk.write(".claude/settings.json", TOKEN_THERE);
    let before = desk.all();
    desk.set_up(&settings).await;
    assert!(desk.has(".config/bcode/auth-broker-device.json"));
    desk.is_cleared(&settings).await;
    assert_eq!(desk.all(), before);
    assert!(
        owner
            .asked()
            .iter()
            .any(|asked| asked.starts_with("remove "))
    );
}

/// Case 3.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_put_there_goes_though_setting_it_up_failed() {
    let desk = Desk::new();
    let script = desk.here.path().join("setup.sh");
    std::fs::write(&script, "exit 1\n").expect("script");
    let settings = format!("{}\n[providers.one.x]", settings(&desk));
    let settings = settings.replace("[providers.one.x]", "");
    let settings = settings.replace(
        "[providers.one]\n",
        &format!("[providers.one]\nsetup = \"{}\"\n", script.display()),
    );
    let before = desk.all();
    let failed = desk.does(&settings, &["setup", "desk", "--yes"]).await;
    assert!(failed.is_err());
    assert_eq!(desk.read(".npm/token").as_deref(), Some("npm-secret"));
    desk.is_cleared(&settings).await;
    assert_eq!(desk.all(), before);

    // One that does not run there leaves nothing of itself, also before it is cleared.
    let desk = Desk::new();
    std::fs::remove_file(desk.home().join("bin/bcode")).expect("no Bcode");
    let build = desk.here.path().join("build");
    std::fs::write(&build, "#!/bin/sh\nexit 1\n").expect("build");
    let settings = format!("providers.one.bcode = \"{}\"", build.display());
    let failed = desk.does(&settings, &["setup", "desk", "--yes"]).await;
    assert!(
        failed
            .expect_err("failed")
            .contains("could not be installed")
    );
    let left = std::fs::read_dir(desk.home().join(".local/lib")).expect("directory");
    assert_eq!(left.count(), 0);

    // The same when Bcode does not work there once it is installed.
    let desk = Desk::new();
    std::fs::remove_file(desk.home().join("bin/bcode")).expect("no Bcode");
    let before = desk.all();
    let build = desk.here.path().join("build");
    std::fs::write(&build, "#!/bin/sh\n[ ! -e ~/.local/bin/bcode ]\n").expect("build");
    let settings = format!("providers.one.bcode = \"{}\"", build.display());
    let failed = desk.does(&settings, &["setup", "desk", "--yes"]).await;
    assert!(failed.expect_err("failed").contains("does not start there"));
    assert!(desk.has(".local/lib/bcode/bcode"));
    desk.is_cleared(&settings).await;
    assert_eq!(desk.all(), before);
}

/// Case 4.
#[tokio::test(flavor = "multi_thread")]
async fn a_broker_that_does_not_answer_keeps_no_copy_there() {
    let desk = Desk::new();
    let owner = Owner::new();
    let settings = format!(
        "{}[providers.one]\nclaude = \"broker\"\nprivate = [\"desk\"]\nagent.harness = \"agent\"\n",
        owner.settings()
    );
    consent::allow(["agent-key".to_owned()]).expect("allowed");
    let before = desk.all();
    desk.set_up(&settings).await;
    assert!(desk.has(".agent/key") && desk.has(".config/bcode/auth-broker-device.json"));
    owner.answers(false);
    let failed = desk.clears(&settings, false, |_| true).await.0;
    assert!(failed.expect_err("failed").contains("auth broker"));
    assert!(!desk.has(".agent/key") && !desk.has(".config/bcode/auth-broker-device.json"));
    // It is not forgotten that this is still to be done.
    assert!(record::is_known("one", "desk"));
    owner.answers(true);
    desk.is_cleared(&settings).await;
    assert!(
        owner
            .asked()
            .iter()
            .any(|asked| asked.starts_with("remove "))
    );
    let mut after = desk.all();
    // The stand-in of an agent leaves its directory, and that it was installed.
    for left in [".agent", ".agent-installed"] {
        after.remove(left);
    }
    assert_eq!(after, before);
}

/// Case 5.
#[tokio::test(flavor = "multi_thread")]
async fn only_sessions_that_were_started_from_here_are_deleted() {
    let desk = Desk::new();
    let ids: Vec<_> = (0..4)
        .map(|_| bcode_session_models::SessionId::new().to_string())
        .collect();
    let [own, first, child, theirs] = &ids[..] else {
        panic!("four sessions");
    };
    let state = ".local/state/bcode";
    for id in &ids {
        desk.write(&format!("{state}/sessions/{id}"), "");
    }
    desk.write(&format!("{state}/machines/boat-1.json"), "{}");
    desk.write(&format!("{state}/permissions"), "its own");
    let before = desk.all();
    desk.write(
        &format!("{state}/children-{first}"),
        &format!("{{\"children\":[{{\"id\":\"{child}\"}}],\"next_after\":null}}"),
    );
    let task = ["task", "desk", "Do it."];
    desk.write("next", first);
    assert_eq!(desk.does("", &task).await, Ok(()));
    // Somebody else's task there, from another computer.
    desk.from("theirs");
    desk.write("next", theirs);
    assert_eq!(desk.does("", &task).await, Ok(()));
    desk.from("mine");

    let done = desk.clears("", true, |_| false).await;
    assert_eq!(done, (Ok(()), Vec::new()));
    let session = |id: &str| desk.has(&format!("{state}/sessions/{id}"));
    assert_eq!(
        [own, first, child, theirs].map(|id| session(id)),
        [true, false, false, true]
    );
    desk.from("theirs");
    desk.is_cleared("").await;
    assert!(session(theirs));
    let mut after = desk.all();
    after.remove(&format!("{state}/children-{first}"));
    let mut expected = before;
    for gone in [first, child] {
        expected.remove(&format!("{state}/sessions/{gone}"));
    }
    after.remove(&format!("{state}/uses"));
    assert_eq!(after, expected);
}

/// Case 6.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_taken_away_while_any_bcode_there_works() {
    let desk = Desk::new();
    let settings = settings(&desk);
    desk.set_up(&settings).await;
    let there = desk.all();
    let daemons = ".local/state/bcode/daemons";
    // Another build, which this one's commands do not find.
    let other = desk.home().join("bin/other-bcode");
    let with = |text: &str| {
        desk.fleet.program("desk", "other-bcode", text);
        let mut daemon = std::process::Command::new(&other)
            .arg("run")
            .spawn()
            .expect("daemon");
        let note = format!(
            "{{\"pid\":{},\"executable_path\":\"{}\",\"later\":[]}}",
            daemon.id(),
            other.display()
        );
        desk.write(&format!("{daemons}/other.json"), &note);
        // Its parent has to notice that it ended.
        std::thread::spawn(move || daemon.wait());
    };
    let is_refused = async |why: &str| {
        let error = desk.clears(&settings, false, |_| true).await.0;
        let error = error.expect_err("refused");
        assert!(
            error.contains(why) && error.contains("nothing was taken"),
            "{error}"
        );
        let mut now = desk.all();
        now.retain(|name, _| there.contains_key(name));
        assert_eq!(now, there);
        assert!(record::is_known("one", "desk"));
    };
    // It ends with the test, however that ends.
    let busy = "#!/bin/sh\n[ \"$1\" = run ] && while sleep 0.1; do [ -e \"$0\" ] && [ ! -e \"$0.end\" ] || exit 0; done\n";
    with(&format!(
        "{busy}echo 'daemon_busy: work goes on in session 1' >&2; exit 1\n"
    ));
    is_refused("work goes on in session 1").await;
    with(&format!(
        "{busy}echo 'No such file (os error 2)' >&2; exit 1\n"
    ));
    is_refused("does not answer").await;
    desk.write(&format!("{daemons}/other.json"), "{");
    is_refused("cannot be read").await;
    // One that has nothing to do stops, also through its own program.
    with(&format!("{busy}: >\"$0.end\"\n"));
    desk.is_cleared(&settings).await;
    assert!(!desk.has(".npm") && !desk.has(".config/bcode"));
}

/// Case 7.
#[tokio::test(flavor = "multi_thread")]
async fn two_computers_that_use_one_do_not_take_away_from_each_other() {
    let settings_of = |desk: &Desk, secret: &str| {
        let private = "[providers.one]\nprivate = [\"desk\"]\nagent.harness = \"agent\"\n";
        let all = settings(desk).replace("npm-secret", secret);
        all.replace("[providers.one]\n", private)
    };
    let token = |letter: &str| format!("sk-ant-oat01-{}", letter.repeat(95));
    for first_leaves_first in [true, false] {
        let desk = Desk::new();
        desk.write(".npm/token", "the owner's");
        desk.write(".claude/settings.json", TOKEN_THERE);
        let before = desk.all();
        for (computer, letter) in [("mine", "m"), ("theirs", "t")] {
            desk.from(computer);
            consent::allow(["agent-key".to_owned()]).expect("allowed");
            claude::write_private(&Slot::Claude.file(), &token(letter)).expect("saved");
            let claude = "claude = \"subscription\"\n[providers.one.credentials.npm]";
            let settings =
                settings_of(&desk, computer).replace("[providers.one.credentials.npm]", claude);
            desk.set_up(&settings).await;
        }
        let claude_there = || {
            let settings = desk.read(".claude/settings.json").unwrap_or_default();
            claude::token_in(&settings).expect("settings")
        };
        assert_eq!(desk.read(".npm/token").as_deref(), Some("theirs"));
        assert_eq!(claude_there(), Some(token("t")));
        let (leaves, stays, letter) = if first_leaves_first {
            ("mine", "theirs", "t")
        } else {
            ("theirs", "mine", "m")
        };
        desk.from(leaves);
        desk.is_cleared("").await;
        // The other one has what it put there, also where that was covered.
        assert_eq!(desk.read(".npm/token").as_deref(), Some(stays));
        assert_eq!(claude_there(), Some(token(letter)));
        let git = desk.read(".gitconfig").unwrap_or_default();
        assert!(git.contains("bcode/machine"), "{git}");
        assert!(desk.has(".config/bcode/machine/gitconfig"));
        // Only one sign-in of a name fits, so that of the one that came last goes with it. The other one
        // notices that when it uses the computer next.
        assert_eq!(desk.has(".agent/key"), first_leaves_first);
        desk.from(stays);
        let usual = settings_of(&desk, stays);
        assert_eq!(desk.does(&usual, &["sync", "desk", "--yes"]).await, Ok(()));
        assert!(desk.has(".agent/key"));
        desk.is_cleared("").await;
        let mut after = desk.all();
        for left in [".agent", ".agent-installed"] {
            after.remove(left);
        }
        assert_eq!(after, before);
    }
}

/// Case 8.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_file_of_the_owner_stays() {
    let desk = Desk::new();
    // Its shell finds Bcode elsewhere.
    desk.write(".local/bin/bcode", BCODE);
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(desk.home().join(".local/bin/bcode"), mode).expect("mode");
    for file in [".profile", ".zshenv", ".gitconfig"] {
        desk.write(file, "");
    }
    let settings = settings(&desk);
    let before = desk.all();
    desk.set_up(&settings).await;
    assert!(
        desk.read(".zshenv")
            .is_some_and(|it| it.contains("bcode/machine"))
    );
    desk.is_cleared(&settings).await;
    let mut after = desk.all();
    // A real Bcode of the computer that runs this test may have been found first, and have noted things.
    after.retain(|name, _| !name.starts_with(".local/state"));
    assert_eq!(after, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bcode_that_came_from_here_goes_with_the_last_one_that_uses_it() {
    let desk = Desk::new();
    std::fs::remove_file(desk.home().join("bin/bcode")).expect("no Bcode");
    let build = desk.here.path().join("build");
    std::fs::write(&build, BCODE).expect("build");
    let settings = format!("providers.one.bcode = \"{}\"", build.display());
    // An older one of its owner that does not start any more comes back.
    for has_own in [false, true] {
        if has_own {
            desk.write(".local/lib/bcode/bcode", "broken");
            let link = desk.home().join(".local/bin/bcode");
            std::fs::create_dir_all(desk.home().join(".local/bin")).expect("directory");
            std::os::unix::fs::symlink("../lib/bcode/bcode", link).expect("link");
        }
        let before = desk.all();
        for computer in ["mine", "theirs"] {
            desk.from(computer);
            desk.set_up(&settings).await;
        }
        desk.write(".local/state/bcode/logs/one", "");
        desk.write(".local/state/bcode/its-own", "");
        desk.write(".cache/bcode/fetched", "");
        desk.from("mine");
        desk.is_cleared(&settings).await;
        assert!(desk.has(".local/lib/bcode/bcode") && desk.has(".local/bin/bcode"));
        desk.from("theirs");
        desk.is_cleared(&settings).await;
        assert!(desk.has(".local/state/bcode/its-own"));
        assert!(!desk.has(".local/state/bcode/logs"));
        let mut after = desk.all();
        // It is somebody's, so what it is in stays too.
        after.retain(|name, _| !name.starts_with(".local/state"));
        if !has_own {
            after.remove(".local");
        }
        assert_eq!(after, before);
        std::fs::remove_dir_all(desk.home().join(".local")).expect("removed");
    }
}

/// The owner has one in another place, which is used.
#[tokio::test(flavor = "multi_thread")]
async fn a_bcode_of_the_owner_is_left_alone() {
    let desk = Desk::new();
    let own = desk.home().join(".nix-profile/bin");
    std::fs::create_dir_all(&own).expect("directory");
    std::fs::rename(desk.home().join("bin/bcode"), own.join("bcode")).expect("moved");
    let build = desk.here.path().join("build");
    std::fs::write(&build, BCODE).expect("build");
    let settings = format!(
        "providers.one.bcode = \"{}\"\nproviders.one.git = {{ name = \"Ada\" }}",
        build.display()
    );
    desk.write(".local/state/bcode/logs/one", "");
    let before = desk.all();
    desk.set_up(&settings).await;
    assert!(!desk.has(".local/lib") && !desk.has(".local/bin"));
    desk.is_cleared(&settings).await;
    assert_eq!(desk.all(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_came_before_the_record_only_goes_with_a_yes_for_each() {
    let desk = Desk::new();
    // It gets a file of its own, in directories that are not there yet.
    desk.fleet.program("desk", "fish", "#!/bin/sh\n");
    let settings = settings(&desk);
    let before = desk.all();
    // As an earlier version left it.
    let older = |desk: &Desk| {
        desk.write(".npm/token", "older");
        desk.write(".config/bcode/bcode.toml", "[older]\n");
        for (file, text) in [
            ("files", ".npm/token\n"),
            ("config-sums", "1 2 ./bcode.toml\n"),
            ("gitconfig", ""),
            ("credentials/npm", "older"),
        ] {
            desk.write(&format!(".config/bcode/machine/{file}"), text);
        }
        desk.write(
            ".gitconfig",
            "[user]\n\tname = Bo\n[include]\n\tpath = ~/.config/bcode/machine/gitconfig\n",
        );
    };
    older(&desk);
    let there = desk.all();
    let (done, asked) = desk.clears(&settings, false, |_| false).await;
    assert!(done.is_err());
    assert_eq!(asked.len(), 4, "{asked:?}");
    assert_eq!(desk.all(), there);

    // The doubt stays when more is put there with a record.
    desk.set_up(&settings).await;
    assert_eq!(desk.read(".npm/token").as_deref(), Some("npm-secret"));
    let (done, asked) = desk.clears(&settings, false, |_| false).await;
    assert_eq!(done, Ok(()));
    assert_eq!(asked.len(), 4, "{asked:?}");
    assert_eq!(desk.read(".npm/token").as_deref(), Some("older"));
    let (done, asked) = desk
        .clears(&settings, false, |it| it.contains("token"))
        .await;
    assert!(done.is_err());
    assert_eq!(asked.len(), 4, "{asked:?}");
    assert!(!desk.has(".npm/token") && desk.has(".config/bcode/bcode.toml"));
    let (_, asked) = desk.clears(&settings, false, |_| true).await;
    assert_eq!(asked.len(), 3, "{asked:?}");
    let mut after = desk.all();
    assert!(
        after
            .remove(".gitconfig")
            .is_some_and(|it| it.ends_with("[user]\n\tname = Bo\n"))
    );
    // Nobody knows who made these, which are empty now.
    for directory in [".npm", ".config"] {
        assert_eq!(after.remove(directory).as_deref(), Some("directory"));
    }
    assert_eq!(after, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rented_machine_keeps_no_record_and_is_not_cleared() {
    let mut desk = Desk::new();
    desk.fleet.fake.access = Access::Private;
    let settings = settings(&desk);
    desk.set_up(&settings).await;
    assert!(desk.has(".npm/token") && !desk.has(".config/bcode/machine/put"));
    let error = desk.clears(&settings, false, |_| true).await.0;
    assert!(
        error
            .expect_err("refused")
            .contains("bcode machine delete desk")
    );
}

/// The computer keeps Git's settings elsewhere, with a link to them.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_a_link_leads_to_is_changed_where_it_is() {
    let desk = Desk::new();
    desk.write("dotfiles/git", "[user]\n\tname = Bo");
    std::os::unix::fs::symlink("dotfiles/git", desk.home().join(".gitconfig")).expect("link");
    let settings = settings(&desk);
    let before = desk.all();
    desk.set_up(&settings).await;
    let git = desk.read("dotfiles/git").expect("settings");
    // The last line had no end, and is still one of its own.
    assert!(git.starts_with("[user]\n\tname = Bo\n[include]\n"), "{git}");
    assert!(desk.all()[".gitconfig"].starts_with("-> "));
    desk.write("dotfiles/git", &format!("{git}[core]\n\tpager = cat\n"));
    desk.is_cleared(&settings).await;
    let mut after = desk.all();
    let git = after.insert("dotfiles/git".to_owned(), before["dotfiles/git"].clone());
    let expected = "[user]\n\tname = Bo\n[core]\n\tpager = cat\n";
    assert!(git.is_some_and(|text| text.ends_with(expected)));
    assert_eq!(after, before);
}

/// The user sends these too, and Bcode adds to them.
#[tokio::test(flavor = "multi_thread")]
async fn files_that_are_sent_and_added_to_come_back_as_they_were() {
    let desk = Desk::new();
    let token = |computer: &str| format!("sk-ant-oat01-{}", computer[..1].repeat(95));
    let settings = "[providers.one]\nclaude = \"subscription\"\ngit = { name = \"Ada\" }\n";
    desk.write(".gitconfig", "[user]\n\tname = Bo");
    desk.write(".claude/settings.json", TOKEN_THERE);
    let before = desk.all();
    let files = [".gitconfig", ".claude/settings.json"];
    let sets_up = async |computer: &str, version: &str| {
        desk.from(computer);
        claude::write_private(&Slot::Claude.file(), &token(computer)).expect("saved");
        let sent = tempfile::tempdir().expect("directory");
        std::fs::create_dir(sent.path().join(".claude")).expect("directory");
        let git = format!("[sent]\n\tversion = {version}\n");
        std::fs::write(sent.path().join(files[0]), git).expect("file");
        let claude = format!("{{\"model\":\"{version}\"}}");
        std::fs::write(sent.path().join(files[1]), claude).expect("file");
        let archive = setup::archive(sent.path(), &files).await.expect("archive");
        let fakes = desk.fleet.fakes();
        let providers = fakes.providers();
        let provider = providers.named("one").await.expect("provider");
        let machine = crate::find::tests::machine("desk", "desk");
        let put = setup::put_files(provider, &machine, &files, &archive).await;
        assert_eq!(put, Ok(()));
        // What was added is in the new ones at once.
        let has = |file: &str, what: &str| desk.read(file).is_some_and(|it| it.contains(what));
        assert!(has(files[0], version) && has(files[1], version));
        desk.set_up(settings).await;
        assert!(has(files[0], version) && has(files[0], "machine/gitconfig"));
        let claude = desk.read(files[1]).expect("settings");
        assert!(
            claude.contains(version) && claude.contains(&token(computer)),
            "{computer} {version}: {claude}"
        );
    };
    // Once more the same, and another version.
    for version in ["one", "one", "two"] {
        sets_up("mine", version).await;
    }
    let (done, _, told) = desk.clears_telling(settings, false, |_| false).await;
    assert!(done.is_ok_and(|last| last.is_some()));
    assert!(!told.contains("before-bcode"), "{told}");
    assert_eq!(desk.all(), before);

    // With another computer, whose additions stay for as long as it uses this one.
    for first in ["mine", "theirs"] {
        for computer in ["mine", "theirs", "mine", "theirs"] {
            sets_up(computer, computer).await;
        }
        desk.from(first);
        let (done, _, told) = desk.clears_telling(settings, false, |_| false).await;
        assert!(done.is_ok_and(|last| last.is_some()));
        assert!(!told.contains("before-bcode"), "{told}");
        let second = if first == "mine" { "theirs" } else { "mine" };
        let git = desk.read(files[0]).expect("settings");
        assert!(
            git.contains(second) && git.contains("machine/gitconfig"),
            "{git}"
        );
        let claude = desk.read(files[1]).expect("settings");
        assert!(
            claude.contains(second) && claude.contains(&token(second)),
            "{claude}"
        );
        desk.from(second);
        let (_, _, told) = desk.clears_telling(settings, false, |_| false).await;
        assert!(!told.contains("before-bcode"), "{told}");
        assert_eq!(desk.all(), before);
    }
}

/// Nothing can be taken out of settings that are not valid, so a token in them is kept in mind.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_in_settings_that_are_not_valid_is_told_when_they_come_back() {
    let desk = Desk::new();
    let file = ".claude/settings.json";
    desk.write(file, "{\"model\":\"first\"}");
    let sign_in = |computer: &str| {
        let token = format!("sk-ant-oat01-{}", computer[..1].repeat(95));
        claude::write_private(&Slot::Claude.file(), &token).expect("saved");
        token
    };
    let settings = "providers.one.claude = \"subscription\"";
    let sent = tempfile::tempdir().expect("directory");
    std::fs::create_dir(sent.path().join(".claude")).expect("directory");
    std::fs::write(sent.path().join(file), "{\"model\":\"sent\"}").expect("file");
    let archive = setup::archive(sent.path(), &[file]).await.expect("archive");
    let fakes = desk.fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = crate::find::tests::machine("desk", "desk");
    let sets_up = async || {
        let put = setup::put_files(provider, &machine, &[file], &archive).await;
        assert_eq!(put, Ok(()));
        desk.set_up(settings).await;
    };
    desk.from("mine");
    let token = sign_in("mine");
    sets_up().await;
    let with = desk.read(file).expect("settings");
    assert!(with.contains(&token));
    let end = with.rfind('}').expect("end");
    let invalid = format!("{},\n}}\n", with[..end].trim_end());
    assert!(serde_json::from_str::<serde_json::Value>(&invalid).is_err());

    // It comes back, or beside what the owner made of the new one.
    let beside = format!("{file}.before-bcode");
    for (is_changed, back) in [(false, file), (true, &*beside)] {
        desk.write(file, &invalid);
        sets_up().await;
        if is_changed {
            desk.write(file, "{\"model\":\"theirs\"}");
        }
        // Told each time, for as long as it is there.
        for _ in 0..2 {
            let (done, _, told) = desk.clears_telling(settings, false, |_| false).await;
            assert!(done.is_ok_and(|last| last.is_none()), "{told}");
            let told_of = told.lines().find(|line| line.contains("still with a"));
            assert!(told_of.is_some_and(|line| line.contains(back)), "{told}");
            assert_eq!(desk.read(back).as_deref(), Some(&*invalid));
        }
        desk.write(back, "{}");
        let (done, _, told) = desk.clears_telling(settings, false, |_| false).await;
        assert!(done.is_ok_and(|last| last.is_some()), "{told}");
        assert!(!desk.has(".config/bcode/machine"));
        for left in [&beside, &format!("{beside}2")] {
            let _ = std::fs::remove_file(desk.home().join(left));
        }
        // The next one begins with a setup of its own.
        if !is_changed {
            sets_up().await;
        }
    }
}

/// Another computer may sign in there, also after a setup that failed.
#[tokio::test(flavor = "multi_thread")]
async fn files_that_cannot_all_be_sent_leave_the_sign_in_there() {
    let desk = Desk::new();
    let token = format!("sk-ant-oat01-{}", "m".repeat(95));
    claude::write_private(&Slot::Claude.file(), &token).expect("saved");
    let settings = "providers.one.claude = \"subscription\"";
    let before = desk.all();
    desk.set_up(settings).await;

    // What is put there after the files.
    let sums = ".config/bcode/machine/home-sums";
    desk.write(&format!("{sums}/in-the-way"), "");
    let files = [".claude/settings.json"];
    let sent = tempfile::tempdir().expect("directory");
    std::fs::create_dir(sent.path().join(".claude")).expect("directory");
    std::fs::write(sent.path().join(files[0]), "{\"model\":\"large\"}").expect("file");
    let archive = setup::archive(sent.path(), &files).await.expect("archive");
    let fakes = desk.fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = crate::find::tests::machine("desk", "desk");
    let put = setup::put_files(provider, &machine, &files, &archive).await;
    assert!(put.is_err());
    let claude = desk.read(files[0]).expect("settings");
    assert!(
        claude.contains("large") && claude.contains(&token),
        "{claude}"
    );
    std::fs::remove_dir_all(desk.home().join(sums)).expect("removed");
    desk.is_cleared(settings).await;
    assert_eq!(desk.all(), before);
}

/// Claude Code there may have its settings elsewhere since.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_is_taken_out_of_the_settings_that_got_it() {
    let desk = Desk::new();
    let token = format!("sk-ant-oat01-{}", "m".repeat(95));
    claude::write_private(&Slot::Claude.file(), &token).expect("saved");
    let settings = "providers.one.claude = \"subscription\"";
    let before = desk.all();
    let profile = desk.read(".profile").expect("profile");
    let moves = |to: &str| {
        let line = format!("export CLAUDE_CONFIG_DIR=\"$HOME/{to}\"\n");
        desk.write(".profile", &format!("{profile}{line}"));
    };
    let has = |file: &str| desk.read(file).is_some_and(|text| text.contains(&token));
    desk.set_up(settings).await;
    assert!(has(".claude/settings.json"));
    // With the next setup only the new one has it.
    moves("one");
    desk.set_up(settings).await;
    assert!(has("one/settings.json") && !has(".claude/settings.json"));
    moves("two");
    desk.is_cleared(settings).await;
    desk.write(".profile", &profile);
    assert_eq!(desk.all(), before);
}

/// What an earlier version kept of the owner's own instructions.
#[tokio::test(flavor = "multi_thread")]
async fn the_owners_instructions_come_back_from_an_earlier_version() {
    let file = ".config/bcode/AGENTS.md";
    // Yes to each, or only to what is not said to be theirs.
    for says_all in [true, false] {
        let desk = Desk::new();
        desk.write(file, "own words\n\nsent\n");
        desk.write(".config/bcode/machine/AGENTS.md", "own words\n");
        desk.write(".config/bcode/machine/config-files", "AGENTS.md\n");
        desk.write(".config/bcode/machine/config-sums", "1 2 ./AGENTS.md\n");
        let (_, asked) = desk
            .clears("", false, |it| says_all || !it.contains("Put back"))
            .await;
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[0].contains("Put back the instructions"), "{asked:?}");
        assert!(!desk.has(".config/bcode/machine"));
        let kept = if says_all {
            file.to_owned()
        } else {
            format!("{file}.before-bcode")
        };
        assert_eq!(desk.read(&kept).as_deref(), Some("own words\n"));
    }
}

/// They stay in front of those that are sent, and what the owner made of both comes back.
#[tokio::test(flavor = "multi_thread")]
async fn instructions_that_were_edited_there_come_back() {
    let desk = Desk::new();
    let file = ".config/bcode/AGENTS.md";
    desk.write(file, "own words\n");
    let sent = tempfile::tempdir().expect("directory");
    let puts = async |text: &str| {
        std::fs::write(sent.path().join("AGENTS.md"), text).expect("file");
        let archive = setup::archive(sent.path(), &["AGENTS.md"]).await;
        desk.library("put_configuration 1", &archive.expect("archive"))
            .await;
    };
    puts("sent\n").await;
    assert_eq!(desk.read(file).as_deref(), Some("own words\n\nsent\n"));
    desk.write(file, "own words\n\nsent\nedited\n");
    for text in ["sent again\n", "and again\n"] {
        puts(text).await;
        let expected = format!("own words\n\n{text}");
        assert_eq!(desk.read(file), Some(expected));
    }
    let (done, _, told) = desk.clears_telling("", false, |_| false).await;
    assert!(done.is_ok_and(|last| last.is_some()));
    assert!(told.contains("AGENTS.md.before-bcode"), "{told}");
    let edited = "own words\n\nsent\nedited\n";
    assert_eq!(desk.read(file).as_deref(), Some(edited));
    let first = desk.read(&format!("{file}.before-bcode"));
    assert_eq!(first.as_deref(), Some("own words\n"));
    assert!(!desk.has(".config/bcode/machine"));
}

/// Somebody signs another account in to `gh` beside the one from here.
#[tokio::test(flavor = "multi_thread")]
async fn it_is_told_that_a_changed_file_still_has_a_credential() {
    let desk = Desk::new();
    let settings = "[providers.one]\ngithub = \"machine\"\n";
    let hosts = ".config/gh/hosts.yml";
    let sent = "github.com:\n    oauth_token: gho_mine\n";
    let signs_in = format!(
        "begin_credentials\nprintf '{}' | sign_gh_in\nprintf gho_mine | \
         put_here \"$d/credentials/github\" credentials\nend_credentials",
        sent.replace('\n', "\\n")
    );
    desk.library(&signs_in, &[]).await;
    assert_eq!(desk.read(hosts).as_deref(), Some(sent));
    // `gh` writes the same in another way.
    desk.write(hosts, &format!("# gh\n{sent}"));
    desk.is_cleared(settings).await;
    assert!(!desk.has(".config"));

    desk.library(&signs_in, &[]).await;
    let other = "work.example:\n    oauth_token: gho_other\n";
    desk.write(hosts, &format!("{sent}{other}"));
    // Neither is it lost when Bcode puts its own there once more.
    desk.library(&signs_in, &[]).await;
    for _ in 0..2 {
        let (done, _, told) = desk.clears_telling(settings, false, |_| false).await;
        assert_eq!(done, Ok(None), "{told}");
        assert!(told.contains("still with a credential"), "{told}");
        assert!(told.contains("hosts.yml"), "{told}");
        assert!(!desk.has(".config/bcode/machine/credentials"));
        let now = desk.read(hosts);
        assert_eq!(now, Some(format!("{sent}{other}")));
    }
    desk.write(hosts, other);
    let (done, ..) = desk.clears_telling(settings, false, |_| false).await;
    assert!(done.is_ok_and(|last| last.is_some()));
    assert_eq!(desk.read(hosts).as_deref(), Some(other));
    assert!(!desk.has(".config/bcode"));
}

/// The secrets of several computers are none of the owner's, also when they send the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_of_another_computer_is_not_the_owners() {
    let desk = Desk::new();
    let settings = settings(&desk);
    let others = settings.replace("npm-secret", "npm-other");
    let last = async |computer: &str, settings: &str| {
        desk.from(computer);
        let (done, _, told) = desk.clears_telling(settings, false, |_| false).await;
        done.expect(&told).is_some()
    };
    let has_secret = || {
        let mut all = desk.all().into_iter();
        all.find(|(_, text)| text.contains("npm-secret"))
    };
    let set_up = async |computer: &str, settings: &str| {
        desk.from(computer);
        desk.set_up(settings).await;
    };
    let before = desk.all();

    // Nothing of the first one stays in what is noted of the other one.
    set_up("mine", &settings).await;
    set_up("other", &others).await;
    assert!(last("mine", &settings).await);
    assert_eq!(has_secret(), None);
    assert!(last("other", &others).await);
    assert_eq!(desk.all(), before);

    // Both send the same, and the owner takes that into their own.
    set_up("mine", &settings).await;
    set_up("other", &settings).await;
    desk.write(".npm/token", "npm-secret\nand more\n");
    assert!(last("mine", &settings).await);
    assert!(!last("other", &settings).await);
    desk.write(".npm/token", "and more\n");
    assert!(last("other", &settings).await);

    // What they made of the first one's lies under that of the other one.
    set_up("mine", &settings).await;
    let edited = "npm-secret\nand more\n";
    desk.write(".npm/token", edited);
    set_up("mine", &settings).await;
    set_up("other", &others).await;
    assert!(!last("mine", &settings).await);
    assert!(last("other", &others).await);
    assert_eq!(desk.read(".npm/token").as_deref(), Some(edited));
    assert!(!last("mine", &settings).await);
    desk.write(".npm/token", "and more\n");
    assert!(last("mine", &settings).await);
    assert_eq!(has_secret(), None);
    assert!(!desk.has(".config/bcode"));
}

/// Somebody else on this computer puts something there while it is cleared.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_still_has_something_is_not_closed() {
    let desk = Desk::new();
    let settings = settings(&desk);
    let before = desk.all();
    desk.set_up(&settings).await;
    let there = desk.all();
    desk.library("leave", &[]).await;
    assert_eq!(desk.all(), there);
    // A Bcode that began once more keeps its program.
    desk.library("begin_program", &[]).await;
    let daemon = format!("{{\"pid\":{},\"later\":[]}}", std::process::id());
    let note = ".local/state/bcode/daemons/one.json";
    let name = std::env::current_exe().expect("program");
    assert!(name.display().to_string().contains("bcode"));
    desk.write(note, &daemon);
    let there = desk.all();
    desk.library("undo_program", &[]).await;
    assert_eq!(desk.all(), there);
    std::fs::remove_file(desk.home().join(note)).expect("ended");
    for above in Path::new(note).ancestors().skip(1).take(2) {
        std::fs::remove_dir(desk.home().join(above)).expect("empty");
    }
    desk.is_cleared(&settings).await;
    assert_eq!(desk.all(), before);
}

/// One that was killed is not waited for, whatever it left.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_that_nobody_holds_is_taken_over() {
    let desk = Desk::new();
    let settings = settings(&desk);
    let before = desk.all();
    // The number of a process that ended, and of one that is no shell.
    let mut ended = std::process::Command::new("true").spawn().expect("process");
    let number = ended.id();
    ended.wait().expect("ended");
    let lock = desk.home().join(".bcode-machine-lock");
    for holder in [number, std::process::id()] {
        std::os::unix::fs::symlink(holder.to_string(), &lock).expect("lock");
        let began = std::time::Instant::now();
        desk.set_up(&settings).await;
        assert!(began.elapsed() < std::time::Duration::from_secs(50));
    }
    // After a restart any other shell may have the number of that one, which began at another time.
    let mut other = std::process::Command::new("sh")
        .args(["-c", "sleep 60; :"])
        .spawn()
        .expect("shell");
    std::os::unix::fs::symlink(format!("{} 1", other.id()), &lock).expect("lock");
    let began = std::time::Instant::now();
    desk.is_cleared(&settings).await;
    assert!(began.elapsed() < std::time::Duration::from_secs(50));
    other.kill().expect("ended");
    other.wait().expect("ended");
    assert_eq!(desk.all(), before);
}

/// Neither is it said that another computer is there, when nothing can be written.
#[tokio::test(flavor = "multi_thread")]
async fn a_home_that_cannot_be_written_to_is_told() {
    let desk = Desk::new();
    let fakes = desk.fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = crate::find::tests::machine("desk", "desk");
    let put = Put::on(provider, &machine).expect("here").expect("put");
    let mode = |mode| std::fs::set_permissions(desk.home(), std::fs::Permissions::from_mode(mode));
    mode(0o555).expect("mode");
    let output = std::process::Command::new("sh")
        .args(["-c", &put.begins()])
        .env("HOME", desk.home())
        .output()
        .expect("shell");
    mode(0o755).expect("mode");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && said.contains("cannot write to"),
        "{said}"
    );
}

/// Nor is it tried for ever when one that was killed left its lock there before.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_that_cannot_be_taken_away_is_told() {
    let desk = Desk::new();
    let fakes = desk.fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let machine = crate::find::tests::machine("desk", "desk");
    let put = Put::on(provider, &machine).expect("here").expect("put");
    let mut ended = std::process::Command::new("true").spawn().expect("process");
    let number = ended.id();
    ended.wait().expect("ended");
    let lock = desk.home().join(".bcode-machine-lock");
    std::os::unix::fs::symlink(format!("{number} 1"), &lock).expect("lock");
    let mode = |mode| std::fs::set_permissions(desk.home(), std::fs::Permissions::from_mode(mode));
    mode(0o555).expect("mode");
    // It sleeps between the tries, and gives up. The test does not wait for that.
    let slept = desk.here.path().join("slept");
    let script = format!(
        "sleep() {{ echo >>'{}'; }}\n{}",
        slept.display(),
        put.begins()
    );
    let mut child = std::process::Command::new("sh")
        .args(["-c", &script])
        .env("HOME", desk.home())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("shell");
    let began = std::time::Instant::now();
    while child.try_wait().expect("status").is_none() {
        if began.elapsed() > std::time::Duration::from_secs(30) {
            child.kill().expect("killed");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let output = child.wait_with_output().expect("output");
    mode(0o755).expect("mode");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.code() == Some(1) && said.contains("cannot write to"),
        "{said}"
    );
    assert!(std::fs::read_to_string(&slept).is_ok_and(|slept| slept.lines().count() == 60));
    assert!(lock.is_symlink());
}

/// The owner has a directory now where a file was put.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_that_took_the_place_of_a_file_stays() {
    let desk = Desk::new();
    let settings = settings(&desk);
    desk.write(".npm/token", "another one\n");
    desk.set_up(&settings).await;
    std::fs::remove_file(desk.home().join(".npm/token")).expect("removed");
    desk.write(".npm/token/theirs", "own");
    let there = desk.does(&settings, &["setup", "desk", "--yes"]).await;
    assert!(there.is_err());
    let (done, _, told) = desk.clears_telling(&settings, false, |_| false).await;
    assert!(done.is_ok_and(|last| last.is_some()), "{told}");
    assert_eq!(desk.read(".npm/token/theirs").as_deref(), Some("own"));
    let files = std::fs::read_dir(desk.home().join(".npm/token")).expect("directory");
    assert_eq!(files.count(), 1);
    let beside = desk.read(".npm/token.before-bcode");
    assert_eq!(beside.as_deref(), Some("another one\n"));
    assert!(!desk.has(".config/bcode/machine"));
}

/// What `bcode auth-broker connect` writes is known before it is there.
#[tokio::test(flavor = "multi_thread")]
async fn what_leads_to_the_broker_goes_and_the_owners_settings_stay() {
    let desk = Desk::new();
    let owner = Owner::new();
    // As the real one does, with the settings that it is told of.
    let connects = r#""auth-broker connect")
    git config --global --add credential.https://github.com.helper "!'bcode' 'auth-broker' git-credential"
    echo "{\"model\":\"opus\",\"apiKeyHelper\":\"'bcode' 'auth-broker' 'token' '--device' 'x'\"}" >"$CLAUDE_CONFIG_DIR/settings.json" ;;
"auth-broker connect")"#;
    let does = BCODE.replace("AUTH*) echo '{}' ;;\n", IDENTIFIES);
    let does = does.replace("\"auth-broker connect\")", connects);
    desk.fleet.program("desk", "bcode", &does);
    let settings = format!(
        "providers.one.github = \"broker\"\nproviders.one.claude = \"broker\"\n{}",
        (owner.settings()).replace("claude = \"team\"", "github = \"team\"\nclaude = \"team\"")
    );
    desk.write(".gitconfig", "[user]\n\tname = Bo\n");
    desk.write(".claude/settings.json", "{\"model\":\"opus\"}");
    let before = desk.all();
    for _ in 0..2 {
        desk.set_up(&settings).await;
        let git = desk.read(".gitconfig").unwrap_or_default();
        assert_eq!(git.matches("git-credential").count(), 1, "{git}");
        let claude = desk.read(".claude/settings.json").unwrap_or_default();
        assert!(claude.contains("apiKeyHelper"), "{claude}");
    }
    let git = desk.read(".gitconfig").unwrap_or_default();
    desk.write(".gitconfig", &format!("{git}[core]\n\tpager = cat\n"));
    desk.is_cleared(&settings).await;
    let git = desk.read(".gitconfig");
    let expected = "[user]\n\tname = Bo\n[core]\n\tpager = cat\n";
    assert_eq!(git.as_deref(), Some(expected));
    desk.write(".gitconfig", "[user]\n\tname = Bo\n");
    assert_eq!(desk.all(), before);
}

#[path = "breaks_tests.rs"]
mod breaks;
