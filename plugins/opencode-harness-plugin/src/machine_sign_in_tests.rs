//! With a program in place of `OpenCode`, whose lists and exports have the shape that its interface
//! and its help describe.
use super::*;
use std::os::unix::fs::PermissionsExt as _;

/// Keeps one file for each account beside its database.
const OPENCODE: &str = r#"#!/bin/sh
[ "$1" = --standalone ] && shift
d="$XDG_DATA_HOME/opencode"
case "$1 $2" in
"auth list") cat "$d/list.json" ;;
"auth export") cat "$d/account-$3" ;;
"auth import") name=${3##*/}; cat "$3" >"$d/account-${name%.json}" ;;
"auth logout") rm "$d/account-$3" ;;
*) exit 1 ;;
esac
"#;

struct Computer(tempfile::TempDir);

impl Computer {
    fn new() -> Self {
        let computer = Self(tempfile::tempdir().expect("directory"));
        for directory in ["data/opencode", "config/opencode", "bin", "pack"] {
            std::fs::create_dir_all(computer.path(directory)).expect("directory");
        }
        computer.write("bin/new", OPENCODE);
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(computer.path("bin/new"), mode).expect("mode");
        std::fs::rename(computer.path("bin/new"), computer.path("bin/opencode")).expect("program");
        computer
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }

    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.path(path), text).expect("written");
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.path(path)).ok()
    }

    fn here(&self) -> Here {
        Here {
            program: self.path("bin/opencode"),
            data: self.path("data/opencode"),
            config: self.path("config/opencode"),
            environment: vec![("XDG_DATA_HOME", self.path("data").into())],
        }
    }

    /// Run a script here, with what was packed on another one.
    fn run(&self, script: &str) -> bool {
        let path = format!("{}:/usr/bin:/bin", self.path("bin").display());
        let status = std::process::Command::new("sh")
            .args(["-c", script])
            .env("HOME", self.0.path())
            .env("PATH", path)
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("SIGN_IN_DIRECTORY", self.path("pack"))
            .status();
        status.expect("shell").success()
    }
}

fn request(name: &str, machine: &Computer) -> PackRequest {
    PackRequest {
        name: name.to_owned(),
        way: SignInWay::Copy,
        directory: machine.path("pack").display().to_string(),
        broker: None,
    }
}

const FILE: &str = r#"{"opencode-go":{"type":"api","key":"secret-go"},
    "someone":{"type":"oauth","refresh":"secret-refresh","access":"secret-access"}}"#;

#[tokio::test]
async fn keys_of_a_file_go_to_a_machine_without_the_accounts_that_are_renewed() {
    let (here, machine) = (Computer::new(), Computer::new());
    let told = find(here.here().accounts().await.as_ref());
    assert_eq!(told.sign_ins.len(), 1);
    assert_eq!(told.sign_ins[0].state, SignInState::SignedOut);

    here.write("data/opencode/auth.json", FILE);
    let told = find(here.here().accounts().await.as_ref()).sign_ins;
    let names: Vec<_> = told
        .iter()
        .map(|one| (&*one.name, one.ways[0].exclusive))
        .collect();
    assert_eq!(names, [(KEYS, false), (ACCOUNTS, true)]);
    assert!(
        !serde_json::to_string(&told)
            .expect("json")
            .contains("secret")
    );
    here.write(
        "data/opencode/auth.json",
        &FILE.replace("secret-go", "secret-new"),
    );
    let newer = find(here.here().accounts().await.as_ref()).sign_ins;
    assert_ne!(newer[0].fingerprint, told[0].fingerprint);
    assert_eq!(newer[1].fingerprint, told[1].fingerprint);

    let packed = pack(&here.here(), &request(KEYS, &machine))
        .await
        .expect("packed");
    assert!(!format!("{packed:?}").contains("secret"));
    assert!(machine.run(&packed.place));
    let placed = machine.read("data/opencode/auth.json").expect("placed");
    assert!(placed.contains("secret-new") && !placed.contains("secret-refresh"));
    assert!(machine.run(&packed.remove));
    assert_eq!(machine.read("data/opencode/auth.json"), None);

    // The version there took the file over into its database.
    assert!(machine.run(&packed.place));
    machine.write("data/opencode/opencode.db", "");
    machine.write("data/opencode/account-opencode-go", "secret");
    assert!(machine.run(&packed.remove));
    assert_eq!(machine.read("data/opencode/account-opencode-go"), None);
    assert!(!machine.run(&packed.place), "it would not be read");
}

#[tokio::test]
async fn accounts_of_a_database_are_moved_by_the_program() {
    let (here, machine) = (Computer::new(), Computer::new());
    here.write("data/opencode/opencode.db", "");
    assert_eq!(
        found(here.here().accounts().await.as_ref(), true).state,
        SignInState::Unknown
    );
    let list = r#"[{"id":"opencode-go","connections":[{"type":"api"}]},
        {"id":"someone","connections":[{"type":"oauth"}]},{"id":"none","connections":[]}]"#;
    here.write("data/opencode/list.json", list);
    here.write("data/opencode/account-opencode-go", "secret-go");
    machine.write("data/opencode/opencode.db", "");
    let packed = pack(&here.here(), &request(KEYS, &machine))
        .await
        .expect("packed");
    assert!(machine.run(&packed.place));
    let account = || machine.read("data/opencode/account-opencode-go");
    assert_eq!(account().as_deref(), Some("secret-go"));
    // It is in the database now, and nowhere else.
    assert_eq!(machine.read("pack/opencode-go.json"), None);
    assert!(machine.run(&packed.place));
    assert!(machine.run(&packed.remove) && machine.run(&packed.remove));
    assert_eq!(account(), None);
}

#[test]
fn a_list_that_is_not_understood_is_none() {
    for text in ["{}", "[{}]", r#"[{"id":"x"}]"#, "3"] {
        assert!(
            listed(&serde_json::from_str(text).expect("json")).is_none(),
            "{text}"
        );
    }
    let unknown = r#"{"data":[{"id":"x","connections":[{"type":"new"}]}]}"#;
    let accounts = listed(&serde_json::from_str(unknown).expect("json")).expect("a list");
    assert!(!accounts["x"].is_key, "it may be renewed");
}

#[test]
fn settings_go_without_anything_that_may_be_secret() {
    let (here, machine) = (Computer::new(), Computer::new());
    let settings = r#"{"model":"mine/large","mcp":{"x":{"headers":{"a":"secret"}}},"provider":{
        "mine":{"npm":"@ai-sdk/x","options":{"baseURL":"https://x.example/v1","apiKey":"secret"},
            "models":{"large":{"name":"Large","headers":{"a":"secret"}}}},
        "other":{"options":{"baseURL":"https://me:secret@x.example"}}}}"#;
    here.write("config/opencode/opencode.json", settings);
    let packed = shared_settings(&here.here(), &machine.path("pack")).expect("packed");
    assert!(machine.run(&packed.packed.expect("settings").place));
    let placed = machine
        .read("config/opencode/opencode.json")
        .expect("settings");
    assert!(!placed.contains("secret"), "{placed}");
    for kept in ["mine/large", "https://x.example/v1", "Large"] {
        assert!(placed.contains(kept), "{placed}");
    }
}
