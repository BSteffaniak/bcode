//! What Bcode puts on a computer, and takes away again, when that breaks off at any step. For each kind of
//! thing a healthy run is counted, and then one breaks off at each of its steps, while its owner changes the
//! same thing. In the end everything is as its owner left it, and either nothing from here is left, or that
//! is told.
//!
//! This only runs in the tests' own home directories.
use super::*;
use crate::{
    ending::Agreed,
    install,
    providers::Provider,
    put,
    share::Share,
    sign_ins::{older::Copies, place},
};
use bcode_machine_models::{Machine, PlacedFile, agent::PackedSignIn};

/// What is put there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Text,
    /// The user sends the file, and Bcode adds lines or a sign-in to it.
    SentText,
    SentClaude,
    File,
    Configuration,
    Credential,
    SignIn,
    Claude,
    Program,
}

/// How a run breaks off at a step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Breaks {
    /// It ends there, as when the computer goes off.
    Off,
    /// Only this step fails.
    Once,
}

/// What happens before `clear` runs twice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Story {
    /// Putting it there breaks off.
    Put,
    /// Then its owner changes it.
    PutThenOwner,
    /// Then it is put there once more.
    PutThenOwnerThenPut,
    /// Taking it away breaks off.
    Clear,
    /// Then its owner changes it.
    ClearThenOwner,
    /// Its owner changed it before.
    OwnerThenClear,
    /// Two computers put it there. Taking away that of the first one breaks off.
    ClearFirst,
    /// The same with the second one.
    ClearSecond,
}

/// All of it but what a shell does by itself, which writes nothing that is in use.
const STEPS: [&str; 6] = ["mv", "cp", "rm", "mkdir", "rmdir", "ln"];
const SECRET: &str = "secret-of-this-computer-1";
const OWN: &str = "the owner's words\n";

/// What the owner made of it.
struct Edited {
    text: String,
    /// They changed what they had at first.
    is_own: bool,
}

struct Run {
    desk: Desk,
    kind: Kind,
    /// What the steps read, and where they are counted.
    steps: PathBuf,
}

impl Run {
    fn new(kind: Kind, shell: &Path, has_own: bool) -> Self {
        let desk = Desk::new();
        std::os::unix::fs::symlink(shell, desk.home().join("bin/sh")).expect("shell");
        let steps = desk.here.path().join("steps");
        let run = Self { desk, kind, steps };
        run.breaks_at(None);
        put::BREAKS.set(format!(". '{}'\n", run.steps.display()));
        if kind == Kind::Program {
            std::fs::remove_file(run.desk.home().join("bin/bcode")).expect("no Bcode");
        }
        if let Some(text) = run.own().filter(|_| has_own) {
            run.desk.write(run.file(), &text);
        }
        run
    }

    /// The file that is replaced or changed.
    const fn file(&self) -> &'static str {
        match self.kind {
            Kind::Text | Kind::SentText => ".gitconfig",
            Kind::File => "notes/one",
            Kind::Configuration => ".config/bcode/bcode.toml",
            Kind::Credential => ".npm/token",
            Kind::SignIn => ".agent/key",
            Kind::Claude | Kind::SentClaude => ".claude/settings.json",
            Kind::Program => ".local/lib/bcode/bcode",
        }
    }

    /// What its owner has there at first.
    fn own(&self) -> Option<String> {
        match self.kind {
            // Its last line has no end.
            Kind::Text => Some("[user]\n\tname = Bo".to_owned()),
            Kind::Claude | Kind::SentClaude => Some(TOKEN_THERE.to_owned()),
            // One that its owner has stays, and nothing is placed.
            Kind::SignIn => None,
            // One that works stays in use.
            Kind::Program => Some("broken".to_owned()),
            _ => Some("the first words\n".to_owned()),
        }
    }

    /// The owner changes what is there now.
    fn changes(&self, breaks: Breaks) -> Edited {
        let now = self.desk.read(self.file());
        let is_own = now.is_some() && now == self.own();
        let new = match self.kind {
            Kind::Claude | Kind::SentClaude => {
                let now = now.unwrap_or_else(|| "{}".to_owned());
                let mut now: serde_json::Value = serde_json::from_str(&now).expect("settings");
                now["model"] = "haiku".into();
                if breaks == Breaks::Once {
                    now["env"]["CLAUDE_CODE_OAUTH_TOKEN"] = "another one".into();
                } else if let Some(token) = now.pointer("/env/CLAUDE_CODE_OAUTH_TOKEN") {
                    // They took it for something else too.
                    now["note"] = token.clone();
                }
                serde_json::to_string_pretty(&now).expect("settings")
            }
            Kind::Program => format!("{BCODE}# {OWN}"),
            Kind::Text => {
                let now = now.unwrap_or_default();
                let end = if now.is_empty() || now.ends_with('\n') {
                    ""
                } else {
                    "\n"
                };
                format!("{now}{end}[core]\n\tpager = own\n")
            }
            // Everything is new, or something is added.
            _ if breaks == Breaks::Once => OWN.to_owned(),
            _ => format!("{}\n{OWN}", now.unwrap_or_default()),
        };
        self.desk.write(self.file(), &new);
        if self.kind == Kind::Program {
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(self.desk.home().join(self.file()), mode).expect("mode");
        }
        Edited { text: new, is_own }
    }

    /// Have the scripts there count their steps, and break off at one of them.
    fn breaks_at(&self, at: Option<(Breaks, usize)>) {
        let count = self.steps.with_extension("count");
        std::fs::write(&count, "").expect("count");
        let (fails, ends) = match at {
            None => ("false".to_owned(), "exit"),
            Some((Breaks::Off, at)) => (format!("[ $of_test_count -ge {at} ]"), "exit"),
            Some((Breaks::Once, at)) => (format!("[ $of_test_count -eq {at} ]"), "return"),
        };
        let mut text = format!(
            "is_off() {{\n\
             echo >>'{count}'\n\
             of_test_count=0\n\
             while read -r of_test_line; do of_test_count=$((of_test_count + 1)); done <'{count}'\n\
             {fails}\n\
             }}\n",
            count = count.display()
        );
        // Not with `command`: when that fails, Bash 3.2 ends, also where a failure is allowed.
        for step in STEPS {
            use std::fmt::Write as _;
            let _ = writeln!(
                text,
                "{step}() {{ if is_off; then {ends} 1; fi; env {step} \"$@\"; }}"
            );
        }
        std::fs::write(&self.steps, text).expect("steps");
    }

    fn count(&self) -> usize {
        let count = std::fs::read_to_string(self.steps.with_extension("count"));
        count.expect("count").lines().count()
    }

    /// Put it there, as `mine` or `theirs`.
    async fn puts(&self, computer: &str) -> Result<(), String> {
        self.desk.from(computer);
        let fakes = self.desk.fleet.fakes();
        let providers = fakes.providers();
        let provider = providers.named("one").await.expect("provider");
        let machine = crate::find::tests::machine("desk", "desk");
        let record = record::Record {
            noted_there: Some(true),
            ..record::load_or_new("one", &machine)
        };
        record::save(provider, &machine, &record).expect("record");
        let secret = format!("{SECRET}-{computer}");
        let shares = |settings: String| self.shares(settings, provider, &machine);
        match self.kind {
            Kind::Text => shares("git = { name = \"Ada\" }".to_owned()).await,
            Kind::Configuration => {
                let layer = self.desk.here.path().join("layer.toml");
                std::fs::write(&layer, format!("[tui]\n# {secret}\n")).expect("layer");
                shares(format!("config = [\"{}\"]", layer.display())).await
            }
            Kind::Credential => {
                shares(format!(
                    "[providers.one.credentials.npm]\nfrom = {{ command = \"echo {secret}\" }}\n\
                     to = {{ file = \"~/.npm/token\" }}"
                ))
                .await
            }
            Kind::File => self.sends(secret, provider, &machine).await,
            // All of it, and then what Bcode adds.
            Kind::SentText => {
                let sent = format!("[sent]\n\tby = {computer}\n");
                self.sends(sent, provider, &machine).await?;
                shares("git = { name = \"Ada\" }".to_owned()).await
            }
            Kind::SentClaude => {
                let sent = format!("{{\"model\":\"sent\",\"by\":\"{computer}\"}}");
                self.sends(sent, provider, &machine).await?;
                let sign_in = claude::SignIn::Subscription(secret);
                claude::apply_over(provider, &machine, &sign_in, true).await
            }
            Kind::SignIn => {
                let file = PlacedFile {
                    name: "key",
                    target: "$HOME/.agent/key",
                    identity: None,
                };
                let breaks = put::BREAKS.with_borrow(Clone::clone);
                let packed = PackedSignIn {
                    place: breaks.clone() + &file.place(),
                    remove: breaks + &file.remove(),
                    check: None,
                    renew_by: None,
                };
                place::place_packed(provider, &machine, ("agent-key", &secret), &packed).await
            }
            Kind::Claude => {
                let sign_in = claude::SignIn::Subscription(secret);
                claude::apply_over(provider, &machine, &sign_in, true).await
            }
            Kind::Program => {
                let build = self.desk.here.path().join("build");
                std::fs::write(&build, format!("{BCODE}# {secret}\n")).expect("build");
                install::ensure(provider, &machine, Some(&build)).await
            }
        }
    }

    async fn sends(
        &self,
        text: String,
        provider: &Provider<'_>,
        machine: &Machine,
    ) -> Result<(), String> {
        let sent = tempfile::tempdir().expect("directory");
        let file = sent.path().join(self.file());
        std::fs::create_dir_all(file.parent().expect("directory")).expect("directory");
        std::fs::write(file, text).expect("file");
        let archive = setup::archive(sent.path(), &[self.file()]).await?;
        setup::put_files(provider, machine, &[self.file()], &archive).await
    }

    async fn shares(
        &self,
        settings: String,
        provider: &Provider<'_>,
        machine: &Machine,
    ) -> Result<(), String> {
        let settings = Settings::of(&format!(
            "[providers.one]\ninherit = false\ngit_author = {}\n{settings}",
            matches!(self.kind, Kind::Text | Kind::SentText)
        ));
        let (_, config) = settings_of(&settings, provider, machine)?;
        let mut share = Share::read(&config, &[], &[], Copies::default()).await?;
        share.complete().await?;
        share.send(provider, machine, &Agreed::All).await.map(drop)
    }

    /// Clear it. Returns whether all is said to be gone, and what was told.
    async fn clears_from(&self, computer: &str) -> Result<(bool, String), String> {
        self.desk.from(computer);
        let (done, _, told) = self.desk.clears_telling("", false, |_| false).await;
        match done {
            Ok(last) => Ok((last.is_some(), told)),
            // The earlier one did all but tell.
            Err(error) if error.contains("nothing was put") => Ok((true, told)),
            Err(error) => Err(error),
        }
    }

    /// Clear it twice when nothing breaks off any more.
    async fn ends(&self, context: &str, before: &BTreeMap<String, String>, edited: Option<Edited>) {
        let file = self.file();
        let has_secret = |text: &String| text.contains(SECRET);
        let first = self.clears_from("mine").await;
        let second = self.clears_from("mine").await;
        for done in [&first, &second] {
            let (is_gone, told) = done
                .as_ref()
                .unwrap_or_else(|why| panic!("{context}: {why}"));
            // A secret that its owner took into what is theirs.
            let is_left = self.kind.is_secret() && self.versions().iter().any(has_secret);
            assert_eq!(*is_gone, !is_left, "{context}: {told}{:?}", self.desk.all());
            let is_told = told
                .lines()
                .any(|line| line.contains("still with a credential from here"));
            assert_eq!(is_told, is_left, "{context}: {told}");
        }
        if !second.expect("cleared").0 {
            for name in self.names() {
                let text = self.desk.read(&name).unwrap_or_default();
                let mine = format!("{SECRET}-mine");
                self.desk.write(&name, &text.replace(&mine, ""));
            }
            let last = self.clears_from("mine").await;
            let is_gone = last.as_ref().is_ok_and(|(is_gone, _)| *is_gone);
            assert!(is_gone, "{context}: {last:?}");
        }

        // What its owner had and has is all there.
        let versions = self.versions();
        let is_own = edited.as_ref().is_some_and(|edited| edited.is_own);
        let own = before.get(file).map(|own| &own[4..]);
        let mine = format!("{SECRET}-mine");
        let edited = edited.map(|edited| {
            if self.kind.is_secret() {
                edited.text.replace(&mine, "")
            } else {
                edited.text
            }
        });
        let has = |text: &str| versions.iter().any(|version| version == text);
        match (self.kind, own, &edited) {
            (Kind::Text, own, Some(_)) => {
                let own = own.map_or_else(String::new, |own| format!("{own}\n"));
                let expected = format!("{own}[core]\n\tpager = own\n");
                assert_eq!(versions, [expected], "{context}");
            }
            (Kind::Claude, own, Some(edited)) => {
                let [now] = &versions[..] else {
                    panic!("{context}: {versions:?}");
                };
                let mut now: serde_json::Value = serde_json::from_str(now).expect("settings");
                assert_eq!(now["model"], "haiku", "{context}");
                let token = now["env"]["CLAUDE_CODE_OAUTH_TOKEN"].take();
                let expected = match own {
                    _ if edited.contains("another one") => serde_json::json!("another one"),
                    Some(_) => serde_json::json!("its own"),
                    None => serde_json::Value::Null,
                };
                assert_eq!(token, expected, "{context}");
            }
            (Kind::SentClaude, own, Some(edited)) => {
                let read = |text: &str| -> serde_json::Value {
                    let mut all: serde_json::Value = serde_json::from_str(text).expect("settings");
                    // It is gone with the token, or has none.
                    let env = all["env"].as_object_mut();
                    if env.is_none_or(|env| {
                        env.retain(|_, value| value != "" && !value.is_null());
                        env.is_empty()
                    }) {
                        all["env"] = serde_json::Value::Null;
                    }
                    all
                };
                let is_there = versions.iter().any(|text| read(text) == read(edited));
                assert!(is_there, "{context}: {edited:?} is lost: {versions:?}");
                assert!(
                    is_own || own.is_none_or(has),
                    "{context}: {own:?} is lost: {versions:?}"
                );
            }
            (_, own, edited) => {
                // Only what was added goes from it.
                let added = "[include]\n\tpath = ~/.config/bcode/machine/gitconfig\n";
                let edited = &edited.as_ref().map(|edited| edited.replace(added, ""));
                if let Some(edited) = edited {
                    assert!(has(edited), "{context}: {edited:?} is lost: {versions:?}");
                }
                if let Some(own) = own {
                    // Unless they replaced it themselves.
                    assert!(
                        is_own || has(own),
                        "{context}: {own:?} is lost: {versions:?}"
                    );
                }
                assert!(
                    versions.iter().all(|text| Some(text) == edited.as_ref()
                        || Some(&**text) == own
                        || edited.is_some()),
                    "{context}: {versions:?}"
                );
            }
        }

        self.has_nothing_else(context, before.clone(), edited.is_some());
    }

    /// Beside the file all is as it was `before`.
    fn has_nothing_else(
        &self,
        context: &str,
        mut before: BTreeMap<String, String>,
        is_edited: bool,
    ) {
        let file = self.file();
        let mut after = self.desk.all();
        for all in [&mut before, &mut after] {
            for name in self.names() {
                all.remove(&name);
            }
            all.remove(file);
            // The owner made it now.
            if is_edited {
                let mut above = Path::new(file).parent();
                while let Some(directory) = above {
                    all.remove(&directory.display().to_string());
                    above = directory.parent();
                }
                // Theirs leads to it.
                if self.kind == Kind::Program {
                    all.remove(".local/bin/bcode");
                    all.remove(".local/bin");
                }
            }
        }
        // Where the last step breaks off, directories stay that nothing is in.
        after.retain(|name, what| before.contains_key(name) || what != "directory");
        let shared: Vec<_> = (before.iter())
            .filter(|(name, what)| after.get(*name) == Some(what))
            .map(|(name, _)| name.clone())
            .collect();
        for name in shared {
            before.remove(&name);
            after.remove(&name);
        }
        assert_eq!(after, before, "{context}");
    }

    /// The file and the copies beside it.
    fn names(&self) -> Vec<String> {
        let file = if self.kind == Kind::Program {
            ".local/lib/bcode"
        } else {
            self.file()
        };
        let all = self.desk.all();
        let beside = format!("{file}.before-bcode");
        let names = all
            .iter()
            .filter(|(name, what)| {
                *what != "directory"
                    && (*name == self.file() || **name == file || name.starts_with(&beside))
            })
            .map(|(name, _)| name.clone());
        names.collect()
    }

    fn versions(&self) -> Vec<String> {
        let names = self.names();
        let read = names.iter().filter_map(|name| self.desk.read(name));
        read.collect()
    }
}

impl Kind {
    /// Whether what is put there is looked for in what its owner made of it.
    const fn is_secret(self) -> bool {
        matches!(
            self,
            Self::Credential | Self::SignIn | Self::Claude | Self::SentClaude
        )
    }
}

/// Have something go wrong at step `at`. Returns whether there was such a step.
async fn goes(
    kind: Kind,
    shell: &Path,
    (story, has_own): (Story, bool),
    breaks: Breaks,
    at: usize,
) -> bool {
    let run = Run::new(kind, shell, has_own);
    let before = run.desk.all();
    let context = format!(
        "{kind:?} {story:?} {breaks:?} at {at}, own: {has_own}, {}",
        shell.display()
    );
    let is_put = async |computer: &str| {
        let put = run.puts(computer).await;
        assert_eq!(put, Ok(()), "{context}");
    };
    let mut edited = None;
    let has_broken = match story {
        Story::Put | Story::PutThenOwner | Story::PutThenOwnerThenPut => {
            run.breaks_at(Some((breaks, at)));
            let _ = run.puts("mine").await;
            let has_broken = run.count() >= at;
            run.breaks_at(None);
            if story != Story::Put {
                edited = Some(run.changes(breaks));
            }
            if story == Story::PutThenOwnerThenPut {
                is_put("mine").await;
            }
            has_broken
        }
        Story::Clear | Story::ClearThenOwner | Story::OwnerThenClear => {
            is_put("mine").await;
            if story == Story::OwnerThenClear {
                edited = Some(run.changes(breaks));
            }
            run.breaks_at(Some((breaks, at)));
            let _ = run.clears_from("mine").await;
            let has_broken = run.count() >= at;
            run.breaks_at(None);
            if story == Story::ClearThenOwner {
                edited = Some(run.changes(breaks));
            }
            has_broken
        }
        Story::ClearFirst | Story::ClearSecond => {
            is_put("theirs").await;
            is_put("mine").await;
            let (first, second) = if story == Story::ClearFirst {
                ("theirs", "mine")
            } else {
                ("mine", "theirs")
            };
            run.breaks_at(Some((breaks, at)));
            let _ = run.clears_from(first).await;
            let has_broken = run.count() >= at;
            run.breaks_at(None);
            for _ in 0..2 {
                let done = run.clears_from(first).await;
                assert!(done.is_ok_and(|(is_gone, _)| is_gone), "{context}");
            }
            if second == "theirs" {
                let done = run.clears_from(second).await;
                assert!(done.is_ok_and(|(is_gone, _)| is_gone), "{context}");
            }
            has_broken
        }
    };
    run.ends(&context, &before, edited).await;
    has_broken
}

const STORIES: [(Story, bool); 11] = [
    (Story::Put, true),
    (Story::Put, false),
    (Story::PutThenOwner, true),
    (Story::PutThenOwner, false),
    (Story::PutThenOwnerThenPut, true),
    (Story::Clear, true),
    (Story::Clear, false),
    (Story::ClearThenOwner, true),
    (Story::OwnerThenClear, true),
    (Story::ClearFirst, true),
    (Story::ClearSecond, true),
];

/// The shells that are here. On a Mac `sh` is Bash.
fn shells() -> Vec<PathBuf> {
    let mut shells = Vec::new();
    for shell in ["/bin/sh", "/bin/dash", "/bin/bash", "/bin/busybox"] {
        let Ok(path) = std::fs::canonicalize(shell) else {
            continue;
        };
        if !shells.contains(&path) {
            shells.push(path);
        }
    }
    shells
}

/// How things of a kind can break off. Usually each step does so once, in one of the stories and one of the
/// shells. All of them in all stories and shells, which takes long, are gone through with
/// `EVERY_STEP=1 cargo test -p bcode_machines_plugin --lib breaks`.
fn at_every_step(kind: Kind) {
    let shells = shells();
    let of = |shells: &[PathBuf], stride| {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(at_steps(kind, shells, stride));
    };
    if std::env::var_os("EVERY_STEP").is_none() {
        of(&shells, STORIES.len() * 2);
        return;
    }
    std::thread::scope(|scope| {
        for shell in &shells {
            scope.spawn(move || of(std::slice::from_ref(shell), 1));
        }
    });
}

/// One of so many steps in each of the stories, in one of the shells after the other.
async fn at_steps(kind: Kind, shells: &[PathBuf], stride: usize) {
    let ways = STORIES
        .iter()
        .flat_map(|story| [Breaks::Off, Breaks::Once].map(|breaks| (*story, breaks)));
    for (number, (story, breaks)) in ways.enumerate() {
        let mut at = number % stride + 1;
        loop {
            let shell = &shells[(at / stride + number) % shells.len()];
            if !Box::pin(goes(kind, shell, story, breaks, at)).await {
                break;
            }
            at += stride;
        }
        assert!(at > 5, "{kind:?} {story:?} has only {at} steps");
    }
}

macro_rules! kinds {
    ($($name:ident: $kind:ident,)*) => {
        $(#[test]
        fn $name() {
            at_every_step(Kind::$kind);
        })*
    };
}

kinds! {
    lines_in_a_file_of_the_owner: Text,
    lines_in_a_file_that_was_sent: SentText,
    a_sign_in_of_claude_code_in_settings_that_were_sent: SentClaude,
    a_file: File,
    the_configuration: Configuration,
    a_credential: Credential,
    a_sign_in: SignIn,
    the_settings_of_claude_code: Claude,
    bcode_itself: Program,
}
