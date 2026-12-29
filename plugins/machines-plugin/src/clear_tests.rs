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
        let done = clear::clear_with(&client, &both.providers(), &settings, options, ask).await;
        (done, asked.into_inner().expect("asked"))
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
    let done = desk.clears(&settings, false, |_| false).await;
    assert_eq!(done, (Ok(()), Vec::new()));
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

#[tokio::test(flavor = "multi_thread")]
async fn what_came_before_the_record_only_goes_with_a_yes_for_each() {
    let desk = Desk::new();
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
