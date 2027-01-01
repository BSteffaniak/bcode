//! Access of machines to a broker, from its beginning to its end.
use super::several_tests::does_with;
use super::*;
use crate::{
    find::tests::{Access, machine},
    fleet::Fleet,
};
use std::path::Path;

/// It makes an identity of the name that it is given.
pub const IDENTIFIES: &str = r#""auth-broker init")
    [ ! -e "$HOME/no-init" ] || exit 1
    printf '{"broker_url":"%s","name":"%s","seed":[%s]}' "$6" "$8" "$$" >"$4"
    echo a-key ;;
"auth-broker connect") echo connected >>"$HOME/connected" ;;
"#;
const DEVICE: &str = ".config/bcode/auth-broker-device.json";

/// Stands in for `bcode auth-broker machines` of the owner.
pub struct Owner(tempfile::TempDir);

impl Owner {
    pub fn new() -> Self {
        let owner = Self(tempfile::tempdir().expect("directory"));
        owner.answers(true);
        owner
    }

    pub fn answers(&self, does: bool) {
        let log = self.0.path().join("log");
        let what = if does {
            format!("shift 4\necho \"$*\" >>'{}'", log.display())
        } else {
            "exit 1".to_owned()
        };
        self.does(&what);
    }

    fn does(&self, what: &str) {
        let program = self.0.path().join("owner.sh");
        // Another test that starts a program meanwhile would keep it open for writing.
        let new = program.with_extension("new");
        std::fs::write(&new, format!("#!/bin/sh\n{what}\n")).expect("program");
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&new, mode).expect("mode");
        std::fs::rename(new, program).expect("program");
    }

    /// It takes longer than anybody waits.
    pub fn hangs(&self) {
        self.does("exec sleep 60");
    }

    /// The settings of a broker with a credential for Claude Code.
    pub fn settings(&self) -> String {
        format!(
            "[broker]\nurl = \"https://broker.example\"\nowner_device = \"{}\"\n\
             claude = \"team\"\n",
            self.0.path().join("owner.json").display()
        )
    }

    /// What it was asked since the last time.
    pub fn asked(&self) -> Vec<String> {
        let log = self.0.path().join("log");
        let asked = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        asked.lines().map(str::to_owned).collect()
    }
}

fn fleet() -> Fleet {
    let fleet = Fleet::new(["web"]);
    let bcode = format!("#!/bin/sh\ncase \"$1 $2\" in\n{IDENTIFIES}esac\n");
    fleet.program("web", "bcode", &bcode);
    fleet
}

fn has_identity(home: &Path) -> bool {
    home.join(DEVICE).exists()
}

fn brokered() -> Option<BTreeSet<String>> {
    record::load("one", &machine("web", "web"))?.brokered
}

const ADDED: &str = "add web --public-key a-key --allow team";

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_create_rotates_the_copied_broker_identity_on_open() {
    let (owner, fleet) = (Owner::new(), fleet());
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.unwrap();
    let web = machine("web", "web");
    let settings = Settings::of(&owner.settings());
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let wares = Box::pin(Wares::read_new(
        &settings,
        provider,
        Record::default(),
        None,
        false,
    ))
    .await
    .unwrap();
    record::save(provider, &web, &wares.pending()).unwrap();
    let device = fleet.home("web").join(DEVICE);
    std::fs::create_dir_all(device.parent().unwrap()).unwrap();
    let copied = r#"{"broker_url":"https://broker.example","name":"source","seed":[1]}"#;
    std::fs::write(&device, copied).unwrap();
    let open = async || Box::pin(refresh_one(&client, &settings, provider, &web, [])).await;
    owner.answers(false);
    open().await;
    let pending = record::load("one", &web).unwrap();
    assert_eq!(pending.access, record::Access::Unfinished);
    assert_eq!(pending.sent, None);
    owner.answers(true);
    open().await;
    assert_eq!(owner.asked(), [ADDED]);
    assert_ne!(std::fs::read_to_string(device).unwrap(), copied);
    let ready = record::load("one", &web).unwrap();
    assert_eq!(ready.access, record::Access::Settled);
    assert_eq!(ready.brokered, Some(BTreeSet::from(["team".into()])));
    assert!(ready.sent.is_some());
    open().await;
    assert_eq!(owner.asked(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_uses_nothing_of_the_broker_has_no_access_and_no_identity() {
    let (owner, fleet) = (Owner::new(), fleet());
    let (fakes, home) = (fleet.fakes(), fleet.home("web"));
    let settings = Settings::of(&owner.settings());
    let sets_up = async |more: &[&str]| {
        let words = [&["setup", "web", "--yes"], more].concat();
        does_with(&settings, &fakes, &words).await
    };
    assert_eq!(sets_up(&[]).await, Ok(()));
    assert_eq!(owner.asked(), [ADDED]);
    assert!(has_identity(&home));
    assert_eq!(brokered(), Some(["team".to_owned()].into()));

    // The identity stays until the broker answered, so that this can be done again.
    let nothing = ["--sign-in", "*=none"];
    owner.answers(false);
    let failed = sets_up(&nothing).await.expect_err("it still has access");
    assert!(failed.contains("auth broker"), "{failed}");
    assert!(has_identity(&home));
    assert_eq!(brokered(), Some(["team".to_owned()].into()), "it may have");
    owner.answers(true);
    assert_eq!(sets_up(&nothing).await, Ok(()));
    assert_eq!(owner.asked(), ["remove web"]);
    assert!(!has_identity(&home));
    assert_eq!(brokered(), Some(BTreeSet::new()));
    // Then there is nothing to end.
    assert_eq!(sets_up(&nothing).await, Ok(()));
    assert_eq!(owner.asked(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_that_change_end_access_but_give_none_to_a_machine_in_use() {
    let (owner, fleet) = (Owner::new(), fleet());
    let (fakes, home) = (fleet.fakes(), fleet.home("web"));
    let usual = Settings::of(&owner.settings());
    let none = Settings::of(&format!("claude = \"none\"\n{}", owner.settings()));
    let set_up = ["setup", "web", "--yes"];
    assert_eq!(does_with(&usual, &fakes, &set_up).await, Ok(()));
    let sync = ["sync", "web", "--yes"];
    assert_eq!(does_with(&usual, &fakes, &sync).await, Ok(()));
    assert_eq!(owner.asked(), [ADDED], "it has it");
    // The broker has nothing for Claude Code for a while.
    let other = owner.settings().replace("claude = ", "github = ");
    let other = Settings::of(&format!(
        "github = \"none\"\n{}",
        other.replace("team", "hub")
    ));
    assert_eq!(does_with(&other, &fakes, &sync).await, Ok(()));
    assert_eq!(owner.asked(), Vec::<String>::new());
    assert!(has_identity(&home));
    assert_eq!(does_with(&none, &fakes, &sync).await, Ok(()));
    assert_eq!(owner.asked(), ["remove web"]);
    assert!(!has_identity(&home));
    // Its agents would lose the identity that they use.
    assert_eq!(does_with(&usual, &fakes, &sync).await, Ok(()));
    assert_eq!(owner.asked(), Vec::<String>::new());

    // Before other work goes to one that nobody uses, it gets what it needs.
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let web = machine("web", "web");
    let done = Box::pin(refresh_unused(&client, &usual, provider, &web, [])).await;
    assert_eq!(done, Ok(()));
    assert_eq!(owner.asked(), [ADDED]);
    assert!(has_identity(&home));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_in_use_keeps_its_identity_until_the_broker_knows_the_next_one() {
    let (owner, fleet) = (Owner::new(), fleet());
    let (fakes, home) = (fleet.fakes(), fleet.home("web"));
    let both = format!("{}github = \"hub\"\n", owner.settings());
    let usual = Settings::of(&both);
    let less = Settings::of(&format!("github = \"none\"\n{both}"));
    let set_up = ["setup", "web", "--yes"];
    assert_eq!(does_with(&usual, &fakes, &set_up).await, Ok(()));
    assert_eq!(
        owner.asked(),
        ["add web --public-key a-key --allow hub --allow team"]
    );
    let identity = || std::fs::read_to_string(home.join(DEVICE)).expect("identity");
    let first = identity();

    let sync = ["sync", "web", "--yes"];
    let fails = async |settings: &Settings, words: &[&str]| {
        assert!(does_with(settings, &fakes, words).await.is_err());
        assert_eq!(identity(), first, "its agents go on with it");
    };
    // Neither the broker nor the program there answers, also when it is only set up again.
    owner.answers(false);
    fails(&less, &sync).await;
    fails(&usual, &set_up).await;
    owner.answers(true);
    fleet.write("web", "no-init", "");
    let error = does_with(&less, &fakes, &sync).await.unwrap_err();
    assert!(
        error.contains("auth-broker init") && error.contains("update"),
        "{error}"
    );
    assert_eq!(identity(), first);
    assert_eq!(owner.asked(), Vec::<String>::new());
    std::fs::remove_file(home.join("no-init")).expect("removed");

    assert_eq!(does_with(&less, &fakes, &sync).await, Ok(()));
    assert_eq!(owner.asked(), [ADDED], "it is tried again");
    assert_ne!(identity(), first);
    assert_eq!(brokered(), Some(["team".to_owned()].into()));
    assert!(
        !home
            .join(".config/bcode/auth-broker-device.new.json")
            .exists()
    );
    assert_eq!(does_with(&less, &fakes, &sync).await, Ok(()));
    assert_eq!(owner.asked(), Vec::<String>::new(), "that was all");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_identity_that_the_user_made_on_their_own_computer_stays() {
    let (owner, mut fleet) = (Owner::new(), fleet());
    fleet.fake.access = Access::Own;
    let (fakes, home) = (fleet.fakes(), fleet.home("web"));
    let settings = Settings::of(&owner.settings());
    std::fs::create_dir_all(home.join(".config/bcode")).expect("directory");
    let theirs = "{\"broker_url\":\"https://x.example\",\"name\":\"desk\",\"seed\":[]}";
    std::fs::write(home.join(DEVICE), theirs).expect("identity");
    let set_up = ["setup", "web", "--yes"];
    assert_eq!(does_with(&settings, &fakes, &set_up).await, Ok(()));
    assert_eq!(owner.asked(), Vec::<String>::new());
    assert!(has_identity(&home));
    // The one from here goes.
    std::fs::write(home.join(DEVICE), theirs.replace("desk", "web")).expect("identity");
    assert_eq!(does_with(&settings, &fakes, &set_up).await, Ok(()));
    assert_eq!(owner.asked(), ["remove web"]);
    assert!(!has_identity(&home));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broker_that_hangs_does_not_hold_up_the_end_of_a_machine() {
    let (owner, fleet) = (Owner::new(), fleet());
    let fakes = fleet.fakes();
    let settings = Settings::of(&owner.settings());
    let set_up = ["setup", "web", "--yes"];
    assert_eq!(does_with(&settings, &fakes, &set_up).await, Ok(()));
    owner.hangs();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("one");
    let web = machine("web", "web");
    let (_, config) = settings_of(&settings, provider, &web).expect("settings");
    let began = std::time::Instant::now();
    let note = crate::setup::disconnect_for_good(provider, &web, &config).await;
    assert!(began.elapsed().as_secs() < 30, "nobody waited for it");
    let note = note.expect("told");
    assert!(note.contains("the broker did not answer within"), "{note}");
    assert!(note.contains("remove web"), "{note}");
}
