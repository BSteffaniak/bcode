//! With a program in place of `OpenCode`, whose lists and exports have the shape that its interface
//! and its help describe.
use super::*;
use std::os::unix::fs::PermissionsExt as _;

/// Keeps one file for each account beside its database, `account-INTEGRATION@ID`. An import adds one,
/// and signing out needs both names.
const OPENCODE: &str = r#"#!/bin/sh
[ "$1" = --standalone ] && shift
d="$XDG_DATA_HOME/opencode"
case "$1 $2" in
"auth list")
    [ ! -e "$d/list.json" ] || { cat "$d/list.json"; exit; }
    echo '{ "data": ['
    echo '  {"name": "Odd \"[{ one", "id": "from-env", "connections": [{"type": "environment", "id": "e"}], "more": {"id": "x"}}'
    for one in "$d"/account-*; do
        [ -e "$one" ] || continue
        one=${one##*/account-}
        echo "  , {\"connections\": [{\"id\": \"${one##*@}\", \"label\": \"Work, mine\", \"active\": true, \"type\": \"api\"}],"
        echo "     \"methods\": [{\"id\": \"key\"}], \"id\": \"${one%@*}\"}"
    done
    echo '] }' ;;
"auth export") cat "$d/account-$3@"* ;;
"auth import")
    [ ! -e "$d/refuses" ] || exit 1
    name=${3##*/}
    echo x >>"$d/count"
    cat "$3" >"$d/account-${name%.json}@new$(wc -l <"$d/count" | tr -d ' ')" ;;
"auth logout") [ -n "$4" ] && rm "$d/account-$3@$4" ;;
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

    /// The accounts in its database, with what they hold.
    fn accounts(&self) -> Vec<(String, String)> {
        let all = std::fs::read_dir(self.path("data/opencode")).expect("directory");
        let names = all.map(|one| one.expect("file").file_name().into_string().expect("name"));
        let mut accounts: Vec<_> = names
            .filter_map(|name| {
                let secret = self.read(&format!("data/opencode/{name}"))?;
                Some((name.strip_prefix("account-")?.to_owned(), secret))
            })
            .collect();
        accounts.sort();
        accounts
    }

    async fn told(&self) -> Vec<FoundSignIn> {
        let here = self.here();
        find(here.accounts().await.as_ref(), !here.has_database()).sign_ins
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
    let told = here.told().await;
    let states: Vec<_> = (told.iter())
        .map(|one| (one.state, one.harnesses.len()))
        .collect();
    // Only a key is missed.
    let signed_out = SignInState::SignedOut;
    assert_eq!(states, [(signed_out, 1), (signed_out, 0)]);

    here.write("data/opencode/auth.json", FILE);
    let told = here.told().await;
    let names: Vec<_> = told
        .iter()
        .map(|one| (&*one.name, one.ways[0].exclusive))
        .collect();
    assert_eq!(names, [(KEYS, false), (ACCOUNTS, true)]);
    // One file cannot hold what is placed and taken back by itself twice.
    assert!(told[0].ways[0].missing.is_none() && told[1].ways[0].missing.is_some());
    assert!(
        !serde_json::to_string(&told)
            .expect("json")
            .contains("secret")
    );
    here.write(
        "data/opencode/auth.json",
        &FILE.replace("secret-go", "secret-new"),
    );
    let newer = here.told().await;
    assert_ne!(newer[0].fingerprint, told[0].fingerprint);
    assert_eq!(newer[1].fingerprint, told[1].fingerprint);

    let packed = pack(&here.here(), &request(KEYS, &machine))
        .await
        .expect("packed");
    assert!(!format!("{packed:?}").contains("secret-"));
    assert!(machine.run(&packed.place));
    let placed = machine.read("data/opencode/auth.json").expect("placed");
    assert!(placed.contains("secret-new") && !placed.contains("secret-refresh"));
    assert!(machine.run(&packed.remove));
    assert_eq!(machine.read("data/opencode/auth.json"), None);

    // The version there took the file over into its database.
    assert!(machine.run(&packed.place));
    machine.write("data/opencode/opencode.db", "");
    machine.write("data/opencode/account-opencode-go@1", "\"secret-new\"");
    machine.write("data/opencode/account-mine@2", "mine");
    assert!(machine.run(&packed.remove));
    assert_eq!(machine.accounts(), [("mine@2".into(), "mine".into())]);
    // The user signed that one out and connected their own since.
    let own = [("opencode-go@3".to_owned(), "mine".to_owned())];
    std::fs::remove_file(machine.path("data/opencode/account-mine@2")).expect("removed");
    machine.write("data/opencode/account-opencode-go@3", "mine");
    assert!(machine.run(&packed.remove));
    assert_eq!(machine.accounts(), own);
    // With both, nobody can tell them apart.
    machine.write("data/opencode/account-opencode-go@4", "secret-new");
    assert!(!machine.run(&packed.remove));
    assert_eq!(machine.accounts().len(), 2);
    assert!(!machine.run(&packed.place), "it would not be read");

    // Alone in the file, the others can be copied, and another account is another one.
    let alone = |id: &str| {
        let account = format!(r#"{{"type":"oauth","refresh":"a-secret","accountId":"{id}"}}"#);
        here.write(
            "data/opencode/auth.json",
            &format!(r#"{{"someone":{account}}}"#),
        );
    };
    alone("a");
    let one = here.told().await.remove(1);
    assert!(one.ways[0].missing.is_none());
    alone("b");
    assert_ne!(here.told().await[1].fingerprint, one.fingerprint);

    // One that is renewed there has other secrets then, so that it is not known to be the user's.
    let machine = Computer::new();
    let packed = pack(&here.here(), &request(ACCOUNTS, &machine)).await;
    let packed = packed.expect("packed");
    assert!(machine.run(&packed.place));
    machine.write("data/opencode/opencode.db", "");
    machine.write("data/opencode/account-someone@1", "renewed");
    assert!(!machine.run(&packed.remove), "it may still be there");
    assert_eq!(machine.accounts().len(), 1);
    std::fs::remove_file(machine.path("data/opencode/account-someone@1")).expect("signed out");
    assert!(machine.run(&packed.remove));
}

const GONE: [(String, String); 0] = [];

/// A computer with two accounts in its database, and a machine with a database.
fn with_databases() -> (Computer, Computer) {
    let (here, machine) = (Computer::new(), Computer::new());
    for one in [&here, &machine] {
        one.write("data/opencode/opencode.db", "");
    }
    let list = r#"[{"id":"opencode-go","connections":[{"type":"api"}]},
        {"id":"someone","connections":[{"type":"oauth"}]},{"id":"none","connections":[]},
        {"id":"variable","connections":[{"type":"environment"}]}]"#;
    here.write("data/opencode/list.json", list);
    here.write("data/opencode/account-opencode-go@1", "secret-go");
    (here, machine)
}

#[tokio::test]
async fn accounts_of_a_database_are_moved_by_the_program() {
    let (here, machine) = with_databases();
    let told = here.told().await;
    let accounts: Vec<_> = told.iter().map(|one| one.account.as_deref()).collect();
    assert_eq!(accounts, [Some("opencode-go"), Some("someone")]);
    let packed = pack(&here.here(), &request(KEYS, &machine))
        .await
        .expect("packed");
    assert!(machine.run(&packed.place));
    let placed = [("opencode-go@new1".to_owned(), "secret-go".to_owned())];
    assert_eq!(machine.accounts(), placed);
    // It is in the database now, and nowhere else.
    assert_eq!(machine.read("pack/opencode-go.json"), None);
    assert!(machine.run(&packed.place));
    assert_eq!(machine.accounts(), placed);
    // The user connected another one of the same integration meanwhile.
    machine.write("data/opencode/account-opencode-go@own", "mine");
    assert!(machine.run(&packed.remove) && machine.run(&packed.remove));
    let own = [("opencode-go@own".to_owned(), "mine".to_owned())];
    assert_eq!(machine.accounts(), own);
}

#[tokio::test]
async fn an_account_that_the_user_connected_on_a_machine_stays() {
    let (here, machine) = with_databases();
    machine.write("data/opencode/account-opencode-go@own", "mine");
    let own = [("opencode-go@own".to_owned(), "mine".to_owned())];
    // Also when a key changes here, for which the earlier one is taken back first.
    for key in ["secret-go", "secret-new"] {
        here.write("data/opencode/account-opencode-go@1", key);
        let packed = pack(&here.here(), &request(KEYS, &machine)).await;
        let packed = packed.expect("packed");
        assert!(machine.run(&packed.place));
        assert_eq!(machine.accounts(), own);
        assert_eq!(machine.read("pack/opencode-go.json"), None);
        assert!(machine.run(&packed.remove));
        assert_eq!(machine.accounts(), own);
    }
}

#[tokio::test]
async fn an_import_that_was_interrupted_is_taken_back_when_it_is_known_which_it_is() {
    let (here, machine) = with_databases();
    let packed = pack(&here.here(), &request(KEYS, &machine)).await;
    let packed = packed.expect("packed");
    machine.write("data/opencode/refuses", "");
    assert!(!machine.run(&packed.place));
    // The program had done it all the same, and nobody noted which one it was.
    machine.write("data/opencode/account-opencode-go@1", "secret-go");
    machine.write("data/opencode/account-opencode-go@2", "secret-go");
    assert!(!machine.run(&packed.remove), "one may still be there");
    assert_eq!(machine.accounts().len(), 2);
    std::fs::remove_file(machine.path("data/opencode/account-opencode-go@2")).expect("removed");
    assert!(machine.run(&packed.remove));
    assert_eq!(machine.accounts(), GONE);

    // A list that is none tells nothing, and changes nothing.
    let packed = pack(&here.here(), &request(KEYS, &machine)).await;
    let packed = packed.expect("packed");
    for list in ["", "{}", "[{", "[]]", "no"] {
        machine.write("data/opencode/list.json", list);
        assert!(!machine.run(&packed.place), "{list}");
    }
    assert_eq!(machine.accounts(), GONE);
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
