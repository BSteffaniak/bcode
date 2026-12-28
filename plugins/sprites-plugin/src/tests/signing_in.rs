//! `bcode sprites login`, with a stand-in for `flyctl`.
use super::*;
use crate::{
    cli::{SignIn, User},
    flyctl::Flyctl,
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};

/// A `flyctl` that notes its arguments. It is signed in while there is a file `organizations`, which
/// `auth login` makes of `after`. The token is in `token`, and it repeats that among its errors.
const FLYCTL: &str = r#"#!/bin/sh
cd "$(dirname "$0")" || exit
echo "$*" >>calls
case "$*" in
version) echo 'fly v0.5.28 linux/amd64' ;;
'orgs list --json') cat organizations ;;
'auth login') mv after organizations ;;
*--help) cat help ;;
'tokens create sprites --org '*' --name Bcode sign-in')
    cat token >&2
    [ ! -e refuses ] || exit 1
    cat token
    ;;
*) exit 2 ;;
esac
"#;

/// Somebody at a terminal, or nobody.
#[derive(Default)]
struct Script {
    is_there: bool,
    answers: VecDeque<&'static str>,
    pastes: Option<&'static str>,
    /// All that was shown.
    seen: Vec<String>,
}

#[derive(Clone, Default)]
struct Somebody(Arc<Mutex<Script>>);

impl Somebody {
    fn script(&self) -> MutexGuard<'_, Script> {
        self.0.lock().expect("script")
    }
}

impl User for Somebody {
    fn is_there(&self) -> bool {
        self.script().is_there
    }

    fn tell(&mut self, text: &str) {
        self.script().seen.push(text.to_owned());
    }

    fn ask(&mut self, question: &str) -> Option<String> {
        self.tell(question);
        assert!(self.is_there(), "nobody is there");
        self.script().answers.pop_front().map(str::to_owned)
    }

    fn ask_secret(&mut self, question: &str) -> Result<String, String> {
        self.tell(question);
        assert!(self.is_there(), "nobody is there");
        let pasted = self.script().pastes.take();
        pasted.map(str::to_owned).ok_or_else(|| "ended".to_owned())
    }

    fn show(&mut self, address: &str) {
        self.tell(&format!("browser: {address}"));
    }
}

struct Desk {
    it: Setup,
    somebody: Somebody,
    sign_in: SignIn,
}

impl Desk {
    /// Signed in to `flyctl` with these organizations.
    fn new(organizations: &str) -> Self {
        let it = setup();
        {
            let mut world = it.fake.world();
            world.tokens.remove(NARROW);
            world.tokens.remove(USAGE);
            world.tokens.insert(PASTED.to_owned(), "pasted".to_owned());
        }
        let at = |name: &str| it.directory.path().join(name);
        program(&at("flyctl"), FLYCTL);
        let somebody = Somebody::default();
        somebody.script().is_there = true;
        let sign_in = SignIn {
            address: it.fake.address.clone(),
            saved: at("config/sprites-token"),
            ssh: Ssh::new(at("ssh"), at("keys")),
            flyctl: Flyctl {
                programs: vec![at("nowhere"), at("flyctl")],
                organization: None,
                has_token: false,
            },
            user: Box::new(somebody.clone()),
        };
        let desk = Self {
            it,
            somebody,
            sign_in,
        };
        desk.write("organizations", organizations);
        desk.write("token", TOKEN);
        desk.write(
            "help",
            "Create Sprites API tokens\n      --name-prefix string",
        );
        desk
    }

    fn at(&self, name: &str) -> PathBuf {
        self.it.directory.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.at(name), text).expect("written");
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.at("calls")).unwrap_or_default()
    }

    fn seen(&self) -> String {
        self.somebody.script().seen.join("\n")
    }

    fn saved(&self) -> Option<String> {
        std::fs::read_to_string(&self.sign_in.saved).ok()
    }

    fn is_valid(&self, token: &str) -> bool {
        self.it.fake.world().tokens.contains_key(token)
    }

    /// Sign in without a token on standard input. Nothing that anybody can see holds one.
    async fn run(&mut self) -> Result<(), String> {
        let done = self.sign_in.run("").await;
        let seen = format!("{done:?} {} {}", self.seen(), self.calls());
        assert!(!seen.contains("fm2_MARKER"), "{seen}");
        done
    }

    /// It ends with the token that the user pastes, after this reason.
    async fn falls_back(&mut self, why: &str, page: &str) {
        self.somebody.script().pastes = Some(PASTED);
        self.run().await.expect("signed in");
        let seen = self.seen();
        assert!(seen.contains(why), "{seen}");
        assert!(seen.contains(&format!("browser: {page}\n")), "{seen}");
        // What was made with it may need it.
        assert!(self.is_valid(PASTED));
        assert_eq!(self.saved().as_deref(), Some(NARROW));
    }

    /// It ends at once for nobody, with this reason, and nothing is saved.
    async fn fails_alone(&mut self, why: &str) {
        self.somebody.script().is_there = false;
        let refused = self.run().await.expect_err("nobody is there");
        assert!(refused.contains(why), "{refused}");
        assert_eq!(self.saved(), None);
    }
}

/// One that the user creates.
const PASTED: &str = "fm2_MARKER-pasted";

type Change = fn(&mut Desk);

const ONE: &str = r#"{"acme":"Acme Ltd"}"#;
const SEVERAL: &str = r#"{"acme":"Acme Ltd","personal":"Some \u001bBody"}"#;
const ANY: &str = "https://fly.io/dashboard";
const ACME: &str = "https://fly.io/dashboard/acme/sprites/tokens";

#[tokio::test]
async fn flyctl_makes_the_token_and_nothing_is_asked() {
    for is_there in [true, false] {
        let mut desk = Desk::new(ONE);
        desk.somebody.script().is_there = is_there;
        assert_eq!(desk.run().await, Ok(()));
        assert_eq!(desk.saved().as_deref(), Some(NARROW));
        assert_eq!(desk.seen(), "");
        let usage = std::fs::read_to_string(desk.at("config/sprites-usage-token"));
        assert_eq!(usage.expect("saved"), USAGE);
        // What was made with it may need it.
        assert!(desk.is_valid(NARROW) && desk.is_valid(USAGE) && desk.is_valid(TOKEN));
        let create = "tokens create sprites --org acme --name Bcode sign-in";
        assert_eq!(
            desk.calls(),
            format!("version\norgs list --json\n{create}\n")
        );
    }
}

#[tokio::test]
async fn one_of_several_organizations_is_chosen() {
    let mut desk = Desk::new(SEVERAL);
    desk.somebody.script().answers = ["7\n", "0\n", "2\n"].into();
    assert_eq!(desk.run().await, Ok(()));
    let seen = desk.seen();
    assert!(seen.starts_with("1. Acme Ltd (acme)\n2. Some Body (personal)\n"));
    assert!(desk.calls().contains("--org personal "));
    // The input ends without an answer.
    let mut desk = Desk::new(SEVERAL);
    desk.run().await.expect_err("nothing was chosen");
    assert_eq!(desk.saved(), None);
    // The environment names it.
    let mut desk = Desk::new(SEVERAL);
    desk.sign_in.flyctl.organization = Some("acme".to_owned());
    assert_eq!(desk.run().await, Ok(()));
    assert!(desk.calls().contains("--org acme "));
    let mut desk = Desk::new(SEVERAL);
    desk.fails_alone("FLY_ORG=NAME: acme, personal").await;
}

#[tokio::test]
async fn flyctl_is_signed_in_first() {
    let signed_out = || {
        let desk = Desk::new(ONE);
        std::fs::rename(desk.at("organizations"), desk.at("after")).expect("signed out");
        desk
    };
    let mut desk = signed_out();
    assert_eq!(desk.run().await, Ok(()));
    assert_eq!(desk.saved().as_deref(), Some(NARROW));
    assert!(desk.calls().contains("auth login\norgs list --json\n"));
    // That fails, or would change nothing.
    let mut desk = signed_out();
    std::fs::remove_file(desk.at("after")).expect("no account");
    desk.falls_back("`flyctl auth login`", ANY).await;
    let mut desk = signed_out();
    desk.sign_in.flyctl.has_token = true;
    desk.falls_back("`flyctl auth login`", ANY).await;
    assert!(!desk.calls().contains("auth login"));
    let mut desk = signed_out();
    desk.fails_alone("`flyctl auth login`").await;
    assert!(!desk.calls().contains("auth login"));
}

#[tokio::test]
async fn without_its_token_the_user_creates_one() {
    let missing: Change = |desk| drop(desk.sign_in.flyctl.programs.pop());
    let refuses: Change = |desk| desk.write("refuses", "");
    let old: Change = |desk| {
        desk.write("token", "Create, list and revoke tokens\n\nUsage:\n");
        desk.write("help", "Create, list and revoke tokens\n\nUsage:\n");
    };
    let rubbish: Change = |desk| desk.write("token", "some words");
    let rubbish_list: Change = |desk| {
        desk.write("organizations", "some words");
        std::fs::remove_file(desk.at("after")).ok();
    };
    // The service does not take it.
    let useless: Change = |desk| desk.write("token", "fm2_MARKER-other");
    // It cannot make another one.
    let limited: Change = |desk| {
        desk.write("token", NARROW);
        (desk.it.fake.world().tokens).insert(NARROW.to_owned(), "narrow".to_owned());
    };
    // The service makes no other.
    let limits: Change = |desk| {
        let told = json!({ "error": "token does not allow this request: token_mint_ttl" });
        desk.it.fake.fail("POST", Fault::Say(403, None, told));
    };
    let cases: [(Change, &str, &str); 8] = [
        (missing, "brew install flyctl", ANY),
        (
            refuses,
            "did not make a token for the organization acme",
            ACME,
        ),
        (old, "too old", ACME),
        (rubbish, "did not make a token", ACME),
        (rubbish_list, "did not tell your organizations", ANY),
        (useless, "is of no use", ACME),
        (limited, "is of no use", ACME),
        (limits, "token_mint_ttl", ACME),
    ];
    for (change, why, page) in cases {
        let mut desk = Desk::new(ONE);
        change(&mut desk);
        desk.falls_back(why, page).await;
        let mut desk = Desk::new(ONE);
        change(&mut desk);
        desk.fails_alone(why).await;
    }
}

#[tokio::test]
async fn a_token_from_standard_input_needs_no_flyctl() {
    let mut desk = Desk::new(ONE);
    desk.somebody.script().is_there = false;
    assert_eq!(desk.sign_in.run(&format!("{TOKEN}\n")).await, Ok(()));
    assert_eq!(desk.saved().as_deref(), Some(NARROW));
    assert_eq!(desk.calls(), "");
    let mut desk = Desk::new(ONE);
    let refused = desk.sign_in.run("two words").await;
    assert_eq!(refused, Err("that is no token".to_owned()));
}

#[tokio::test]
async fn another_organization_is_replaced_only_after_a_question() {
    let desk = || {
        let desk = Desk::new(ONE);
        std::fs::create_dir_all(desk.at("config")).expect("directory");
        desk.write("config/sprites-token", BOUND);
        let mut world = desk.it.fake.world();
        world.tokens.insert(BOUND.to_owned(), "before".to_owned());
        world.organizations = [(BOUND.to_owned(), "old-org")].into();
        drop(world);
        desk
    };
    let mut no = desk();
    let unused = |desk: &Desk| !desk.is_valid(TOKEN);
    no.somebody.script().answers = ["\n"].into();
    assert_eq!(no.run().await, Err("nothing was changed".to_owned()));
    assert_eq!(no.saved().as_deref(), Some(BOUND));
    assert!(no.seen().contains("old-org") && unused(&no));
    let mut yes = desk();
    yes.somebody.script().answers = ["y\n"].into();
    assert_eq!(yes.run().await, Ok(()));
    assert_eq!(yes.saved().as_deref(), Some(NARROW));
    let mut nobody = desk();
    nobody.somebody.script().is_there = false;
    let refused = nobody.run().await.expect_err("nobody can answer");
    assert!(
        refused.contains("bcode machine logout sprites"),
        "{refused}"
    );
    assert_eq!(nobody.saved().as_deref(), Some(BOUND));
    assert!(unused(&nobody));
    // Which one it is cannot be told just now.
    let mut unknown = desk();
    unknown.it.fake.fail("GET", Fault::Spare);
    let told = json!({ "error": "not now" });
    unknown.it.fake.fail("GET", Fault::Say(403, None, told));
    let refused = unknown.run().await.expect_err("not known");
    assert!(refused.contains("nothing was changed"), "{refused}");
    assert_eq!(unknown.saved().as_deref(), Some(BOUND));
    // One that has ended is of no use, so it is replaced.
    let mut ended = desk();
    ended.it.fake.world().tokens.remove(BOUND);
    assert_eq!(ended.run().await, Ok(()));
    assert_eq!(ended.saved().as_deref(), Some(NARROW));
}

#[tokio::test]
async fn the_token_of_flyctl_is_ended_after_a_failure() {
    let told = json!({ "error": "not now" });
    let mut desk = Desk::new(ONE);
    (desk.it.fake).fail("POST", Fault::Say(403, None, told.clone()));
    desk.fails_alone("is of no use").await;
    assert!(!desk.is_valid(TOKEN));
    // The user is told when that fails.
    let mut desk = Desk::new(ONE);
    (desk.it.fake).fail("POST", Fault::Say(403, None, told.clone()));
    desk.it.fake.fail("DELETE", Fault::Say(403, None, told));
    desk.fails_alone("is of no use").await;
    let seen = desk.seen();
    assert!(
        seen.contains("“Bcode sign-in” is still at Fly.io"),
        "{seen}"
    );
    assert!(seen.contains(&format!("Revoke it at {ACME}.")), "{seen}");
}

#[tokio::test]
async fn without_a_token_for_usage_the_rest_works() {
    let mut desk = Desk::new(ONE);
    std::fs::create_dir_all(desk.at("config")).expect("directory");
    desk.write("config/sprites-usage-token", "of another organization");
    let made = json!({ "id": "narrow", "token": NARROW });
    (desk.it.fake).fail("POST", Fault::Say(201, None, made));
    let told = json!({ "error": "not now" });
    (desk.it.fake).fail("POST", Fault::Say(403, None, told));
    assert_eq!(desk.run().await, Ok(()));
    assert_eq!(desk.saved().as_deref(), Some(NARROW));
    let seen = desk.seen();
    assert!(seen.contains("usage` will not work"), "{seen}");
    assert!(!desk.at("config/sprites-usage-token").exists());
}
