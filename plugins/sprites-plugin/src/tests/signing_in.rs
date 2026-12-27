//! `bcode sprites login`.
use super::*;
use crate::cli::{SignIn, User};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};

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
    fn new() -> Self {
        let it = setup();
        {
            let mut world = it.fake.world();
            world.tokens.remove(NARROW);
            world.tokens.remove(USAGE);
            world.tokens.insert(PASTED.to_owned(), "pasted".to_owned());
        }
        let at = |name: &str| it.directory.path().join(name);
        let somebody = Somebody::default();
        somebody.script().is_there = true;
        let sign_in = SignIn {
            address: it.fake.address.clone(),
            saved: at("config/sprites-token"),
            ssh: Ssh::new(at("ssh"), at("keys")),
            user: Box::new(somebody.clone()),
        };
        Self {
            it,
            somebody,
            sign_in,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.it.directory.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.at(name), text).expect("written");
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
        let seen = format!("{done:?} {}", self.seen());
        assert!(!seen.contains("fm2_MARKER"), "{seen}");
        done
    }
}

/// One that the user creates.
const PASTED: &str = "fm2_MARKER-pasted";

#[tokio::test]
async fn the_user_creates_the_token_that_makes_the_others() {
    let mut desk = Desk::new();
    desk.somebody.script().pastes = Some(PASTED);
    assert_eq!(desk.run().await, Ok(()));
    assert_eq!(desk.saved().as_deref(), Some(NARROW));
    let usage = std::fs::read_to_string(desk.at("config/sprites-usage-token"));
    assert_eq!(usage.expect("saved"), USAGE);
    // What was made with it may need it.
    assert!(desk.is_valid(NARROW) && desk.is_valid(USAGE) && desk.is_valid(PASTED));
    assert!(desk.seen().contains("browser: https://fly.io/dashboard"));
    // Nobody can do that.
    let mut desk = Desk::new();
    desk.somebody.script().is_there = false;
    let refused = desk.run().await.expect_err("nobody is there");
    assert!(refused.contains("standard input"), "{refused}");
    assert_eq!(desk.saved(), None);
}

#[tokio::test]
async fn a_token_from_standard_input_needs_nobody() {
    let mut desk = Desk::new();
    desk.somebody.script().is_there = false;
    assert_eq!(desk.sign_in.run(&format!("{TOKEN}\n")).await, Ok(()));
    assert_eq!(desk.saved().as_deref(), Some(NARROW));
    let mut desk = Desk::new();
    let refused = desk.sign_in.run("two words").await;
    assert_eq!(refused, Err("that is no token".to_owned()));
}

#[tokio::test]
async fn another_organization_is_replaced_only_after_a_question() {
    let desk = || {
        let desk = Desk::new();
        std::fs::create_dir_all(desk.at("config")).expect("directory");
        desk.write("config/sprites-token", BOUND);
        let mut world = desk.it.fake.world();
        world.tokens.insert(BOUND.to_owned(), "before".to_owned());
        world.organizations = [(BOUND.to_owned(), "old-org")].into();
        drop(world);
        desk
    };
    let mut no = desk();
    no.somebody.script().answers = ["\n"].into();
    assert_eq!(
        no.sign_in.run(TOKEN).await,
        Err("nothing was changed".to_owned())
    );
    assert_eq!(no.saved().as_deref(), Some(BOUND));
    assert!(no.seen().contains("old-org"));
    let mut yes = desk();
    yes.somebody.script().answers = ["y\n"].into();
    assert_eq!(yes.sign_in.run(TOKEN).await, Ok(()));
    assert_eq!(yes.saved().as_deref(), Some(NARROW));
    let mut nobody = desk();
    nobody.somebody.script().is_there = false;
    let refused = nobody
        .sign_in
        .run(TOKEN)
        .await
        .expect_err("nobody can answer");
    assert!(
        refused.contains("bcode machine logout sprites"),
        "{refused}"
    );
    assert_eq!(nobody.saved().as_deref(), Some(BOUND));
}

#[tokio::test]
async fn without_a_token_for_usage_the_rest_works() {
    let mut desk = Desk::new();
    std::fs::create_dir_all(desk.at("config")).expect("directory");
    desk.write("config/sprites-usage-token", "of another organization");
    let made = json!({ "id": "narrow", "token": NARROW });
    (desk.it.fake).fail("POST", Fault::Say(201, None, made));
    let told = json!({ "error": "not now" });
    (desk.it.fake).fail("POST", Fault::Say(403, None, told));
    assert_eq!(desk.sign_in.run(TOKEN).await, Ok(()));
    assert_eq!(desk.saved().as_deref(), Some(NARROW));
    let seen = desk.seen();
    assert!(seen.contains("usage` will not work"), "{seen}");
    assert!(!desk.at("config/sprites-usage-token").exists());
}
