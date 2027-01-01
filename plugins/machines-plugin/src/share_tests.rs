use super::*;
use crate::config::{CredentialSource, CredentialTarget};
use std::process::Command as Program;

/// A machine's home directory, whose shell and Git see nothing of this computer's.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        let home = Self(tempfile::tempdir().expect("directory"));
        fs::create_dir_all(home.path(".config/bcode")).expect("configuration");
        home
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).unwrap_or_default()
    }

    fn sh(&self, script: &str, input: &[u8]) -> String {
        use std::io::Write as _;
        let mut child = Program::new("sh")
            .args(["-c", script])
            .env("HOME", self.0.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GH_CONFIG_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("shell");
        let mut stdin = child.stdin.take().expect("input");
        stdin.write_all(input).expect("send");
        drop(stdin);
        let output = child.wait_with_output().expect("wait");
        assert!(output.status.success(), "{script}");
        String::from_utf8(output.stdout).expect("text")
    }

    fn receive(&self, share: &Share) {
        self.sh("sh -s", share.script(None).expect("script").as_bytes());
    }

    /// What sending this would replace there.
    fn changed(&self, share: &Share) -> Changed {
        let staged = tempfile::tempdir().expect("directory");
        let home = self.0.path().to_str().expect("text");
        let names = share.stage(staged.path(), home).expect("stage");
        let mut wanted = sums("c", staged.path(), &names).expect("sums");
        wanted.push_str(&share.credential_sums().expect("sums"));
        changed_there(&self.sh(CHANGED, wanted.as_bytes())).expect("answer")
    }

    async fn send(&self, share: &Share) {
        let staged = tempfile::tempdir().expect("directory");
        let home = self.0.path().to_str().expect("text");
        let names = share.stage(staged.path(), home).expect("stage");
        let packed = if names.is_empty() {
            Vec::new()
        } else {
            archive(staged.path(), &names).await.expect("archive")
        };
        self.sh(&configuration_command(&names), &packed);
        self.receive(share);
    }

    fn password(&self, host: &str) -> String {
        let question = format!("protocol=https\nhost={host}\n\n");
        self.sh("git credential fill 2>/dev/null || :", question.as_bytes())
    }
}

fn credential(name: &str, value: &str, to: CredentialTarget) -> Credential {
    let config = CredentialConfig {
        enabled: true,
        from: CredentialSource::default(),
        to,
    };
    Credential {
        name: name.to_owned(),
        config,
        value: Some(value.as_bytes().to_vec()),
    }
}

fn everything() -> Share {
    Share {
        may_drop_settings: false,
        name: Some("It's \"Me\" \\ ; #".to_owned()),
        email: Some("me@example.com".to_owned()),
        configuration: None,
        github: Some(Github {
            token: "gho_secret".to_owned(),
            login: Some("me".to_owned()),
        }),
        is_copy: false,
        note: None,
        credentials: vec![
            credential(
                "npm",
                "it's $HOME `x`\nand more",
                CredentialTarget {
                    env: Some("NPM_TOKEN".to_owned()),
                    file: Some("~/.secret/it's".to_owned()),
                    ..CredentialTarget::default()
                },
            ),
            credential(
                "lab",
                "glpat",
                CredentialTarget {
                    git: Some("gitlab.example:8443".to_owned()),
                    username: Some("oauth2".to_owned()),
                    ..CredentialTarget::default()
                },
            ),
        ],
    }
}

#[test]
fn a_machine_uses_what_it_gets_and_gives_it_back() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = Home::new();
    fs::write(home.path(".gitconfig"), "[core]\n\tpager = cat\n").expect("settings");
    // Sending again changes nothing.
    for _ in 0..2 {
        home.receive(&everything());
        assert_eq!(
            home.sh("git config user.name", b"").trim_end(),
            "It's \"Me\" \\ ; #"
        );
        assert_eq!(
            home.sh("git config user.email", b"").trim_end(),
            "me@example.com"
        );
        assert_eq!(home.sh("git config core.pager", b"").trim_end(), "cat");
        let answer = home.password("github.com");
        assert!(
            answer.contains("username=x-access-token\npassword=gho_secret\n"),
            "{answer}"
        );
        let answer = home.password("gitlab.example:8443");
        assert!(
            answer.contains("username=oauth2\npassword=glpat\n"),
            "{answer}"
        );
        assert!(!home.password("example.com").contains("password"));
        assert_eq!(
            home.sh("git ls-remote --get-url git@github.com:a/b.git", b"")
                .trim_end(),
            "https://github.com/a/b.git"
        );
        assert!(
            home.read(".config/gh/hosts.yml")
                .contains("oauth_token: gho_secret")
        );
        assert_eq!(home.read(".secret/it's"), "it's $HOME `x`\nand more");
        assert_eq!(
            home.sh(". \"$HOME/.profile\"; printf %s \"$NPM_TOKEN\"", b""),
            "it's $HOME `x`\nand more"
        );
    }
    assert_eq!(
        home.read(".profile").matches("machine/environment").count(),
        2
    );
    assert_eq!(home.read(".gitconfig").matches("[include]").count(), 1);
    for private in [
        ".secret/it's",
        ".config/gh/hosts.yml",
        ".config/bcode/machine/credentials/npm",
    ] {
        let mode = fs::metadata(home.path(private))
            .expect(private)
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "{private}");
    }

    home.receive(&Share::default());
    assert_eq!(
        home.sh("git config user.name || echo none", b"").trim_end(),
        "none"
    );
    assert!(!home.password("github.com").contains("password"));
    assert_eq!(
        home.sh(". \"$HOME/.profile\"; printf %s \"$NPM_TOKEN\"", b""),
        ""
    );
    let left = home.sh("grep -rlE 'gho_secret|glpat|and more' \"$HOME\" || :", b"");
    assert_eq!(left, "");
}

#[test]
fn a_sign_in_made_on_the_machine_stays() {
    let home = Home::new();
    fs::create_dir_all(home.path(".config/gh")).expect("directory");
    fs::write(home.path(".config/gh/hosts.yml"), "github.com: theirs").expect("hosts");
    home.receive(&everything());
    home.receive(&Share::default());
    assert_eq!(home.read(".config/gh/hosts.yml"), "github.com: theirs");
    // The same when it took the place of the one sent.
    fs::remove_file(home.path(".config/gh/hosts.yml")).expect("remove");
    home.receive(&everything());
    fs::write(home.path(".config/gh/hosts.yml"), "github.com: theirs").expect("hosts");
    home.receive(&Share::default());
    assert_eq!(home.read(".config/gh/hosts.yml"), "github.com: theirs");
}

#[tokio::test]
async fn the_configuration_arrives_with_the_machines_paths() {
    let here = std::env::home_dir()
        .expect("home")
        .to_string_lossy()
        .into_owned();
    let source = tempfile::tempdir().expect("directory");
    let skills = source.path().join("skills");
    fs::create_dir_all(skills.join("one")).expect("skills");
    fs::write(skills.join("one/SKILL.md"), format!("See {here}/x")).expect("skill");
    // A link that leads back, and one to nothing.
    std::os::unix::fs::symlink(&skills, skills.join("one/again")).expect("link");
    std::os::unix::fs::symlink("missing", skills.join("gone")).expect("link");
    let providers = source.path().join("providers");
    fs::create_dir(&providers).expect("providers");
    fs::write(
        providers.join("a.toml"),
        format!("vault = \"{here}/vault\""),
    )
    .expect("provider");
    let share = |settings: &str, entries: Vec<PathBuf>| Share {
        configuration: Some(Configuration {
            settings: settings.to_owned(),
            entries,
            ..Configuration::default()
        }),
        ..Share::default()
    };
    let home = Home::new();
    let there = home.0.path().to_string_lossy().into_owned();
    let send = async |share: &Share| {
        let staged = tempfile::tempdir().expect("directory");
        let names = share.stage(staged.path(), &there).expect("stage");
        let packed = archive(staged.path(), &names).await.expect("archive");
        home.sh(&configuration_command(&names), &packed);
    };
    let edited = |share: &Share| !home.changed(share).configuration.is_empty();
    let settings = |text: &str| share(text, Vec::new());

    assert!(!edited(&settings("two = 2")));
    send(&share(
        &format!("path = \"{here}/y\""),
        vec![skills.clone(), providers],
    ))
    .await;
    assert_eq!(
        home.read(".config/bcode/bcode.toml"),
        format!("path = \"{there}/y\"")
    );
    assert_eq!(
        home.read(".config/bcode/providers/a.toml"),
        format!("vault = \"{there}/vault\"")
    );
    // Only settings are changed on the way.
    assert_eq!(
        home.read(".config/bcode/skills/one/SKILL.md"),
        format!("See {here}/x")
    );
    assert!(!edited(&settings("two = 2")));

    // What an agent changed there is noticed, and set aside instead of lost.
    fs::write(home.path(".config/bcode/bcode.toml"), "mine = true").expect("edit");
    fs::write(home.path(".config/bcode/auth-broker-device.json"), "key").expect("device");
    assert!(edited(&settings("two = 2")));
    send(&share("two = 2", vec![skills])).await;
    assert_eq!(home.read(".config/bcode/bcode.toml"), "two = 2");
    assert_eq!(
        home.read(".config/bcode/bcode.toml.replaced"),
        "mine = true"
    );
    assert!(!home.path(".config/bcode/providers").exists());

    home.sh(&configuration_command(&[]), b"");
    assert!(!home.path(".config/bcode/bcode.toml").exists());
    assert!(!home.path(".config/bcode/skills").exists());
    assert_eq!(home.read(".config/bcode/auth-broker-device.json"), "key");
}

#[tokio::test]
async fn agents_are_told_the_users_instructions_and_then_the_machines() {
    let source = tempfile::tempdir().expect("directory");
    let own = source.path().join("AGENTS.md");
    let general = source.path().join("general.md");
    fs::write(&own, "Mine.\n").expect("own");
    fs::write(&general, "\nFor all machines.\n\n").expect("general");
    let config = |files: &[&PathBuf]| MachinesConfig {
        inherit: Some(false),
        instructions: files.iter().map(|file| (*file).clone()).collect(),
        ..MachinesConfig::default()
    };
    // As it is for a machine that inherits, whose files come from the user's directory.
    let share = |files: &[&PathBuf], more: &[String], own: Option<&PathBuf>| {
        let instructions = instructions(&config(files), more, own).expect("instructions");
        Share {
            configuration: Some(Configuration {
                entries: own.cloned().into_iter().collect(),
                instructions,
                ..Configuration::default()
            }),
            ..Share::default()
        }
    };
    let home = Home::new();
    let file = ".config/bcode/AGENTS.md";
    let send = async |share: &Share| {
        let staged = tempfile::tempdir().expect("directory");
        let names = share.stage(staged.path(), "/home/me").expect("stage");
        let packed = if names.is_empty() {
            Vec::new()
        } else {
            archive(staged.path(), &names).await.expect("archive")
        };
        home.sh(&configuration_command(&names), &packed);
    };
    let this = ["For this one.".to_owned()];
    let all = share(&[&general], &this, Some(&own));
    // Sending again does not repeat anything.
    for _ in 0..2 {
        send(&all).await;
        assert_eq!(
            home.read(file),
            "Mine.\n\nFor all machines.\n\nFor this one.\n"
        );
    }
    let fewer = share(&[], &this, Some(&own));
    assert_ne!(
        all.fingerprint(b"").expect("all"),
        fewer.fingerprint(b"").expect("fewer")
    );
    send(&fewer).await;
    assert_eq!(home.read(file), "Mine.\n\nFor this one.\n");
    send(&share(&[], &[], Some(&own))).await;
    assert_eq!(home.read(file), "Mine.\n");
    send(&Share::default()).await;
    assert!(!home.path(file).exists());

    // A computer the user already had keeps its own files.
    let settings = ".config/bcode/bcode.toml";
    fs::write(home.path(file), "Of this computer.\n").expect("own");
    fs::write(home.path(settings), "own = 1").expect("settings");
    let only = share(&[&general], &[], None);
    for _ in 0..2 {
        send(&only).await;
        assert_eq!(home.read(file), "Of this computer.\n\nFor all machines.\n");
        assert_eq!(home.read(settings), "own = 1");
        assert_eq!(home.changed(&only), Changed::default());
    }
    send(&Share::default()).await;
    assert_eq!(home.read(file), "Of this computer.\n");
    assert_eq!(home.read(settings), "own = 1");
}

#[tokio::test]
async fn unusable_instructions_show_before_there_is_a_machine() {
    let source = tempfile::tempdir().expect("directory");
    let read = async |content: Option<&[u8]>| {
        let path = source.path().join("told.md");
        if let Some(content) = content {
            fs::write(&path, content).expect("file");
        }
        let config = MachinesConfig {
            inherit: Some(false),
            git_author: Some(false),
            github: Some(config::GithubSignIn::None),
            instructions: vec![path],
            ..MachinesConfig::default()
        };
        Share::read(&config, &[], &[], Copies::default()).await
    };
    assert!(read(None).await.is_err());
    assert!(read(Some(&[0xff])).await.is_err());
    assert!(read(Some(&vec![b'x'; 300_000])).await.is_err());
    assert!(!read(Some(b"Told.")).await.expect("share").is_empty());
    assert!(read(Some(b"\n")).await.expect("share").is_empty());
}

#[tokio::test]
async fn credentials_are_checked_before_there_is_a_machine() {
    let config = |text: &str| -> CredentialConfig { toml::from_str(text).expect("credential") };
    let read = |name: &str, text: &str| {
        credentials(&MachinesConfig {
            credentials: [(name.to_owned(), config(text))].into(),
            ..MachinesConfig::default()
        })
    };
    let to = "to = { env = \"TOKEN\" }\n";
    let good = format!("{to}from = {{ command = \"printf 'a b\\\\n'\" }}");
    let mut share = Share {
        credentials: read("one", &good).expect("credential"),
        ..Share::default()
    };
    let before = share.fingerprint(b"").expect("fingerprint");
    share.complete().await.expect("command");
    assert_eq!(share.credentials[0].value.as_deref(), Some(&b"a b"[..]));
    // The answer of a command is not known when changes are looked for.
    assert_eq!(share.fingerprint(b"").expect("fingerprint"), before);
    assert_ne!(share.fingerprint(b"other").expect("fingerprint"), before);
    for command in ["false", "true"] {
        let mut share = Share {
            credentials: read("one", &format!("{to}from = {{ command = \"{command}\" }}"))
                .expect("credential"),
            ..Share::default()
        };
        assert!(share.complete().await.is_err(), "{command}");
    }
    for (name, text) in [
        ("one", to.to_owned()),
        ("one", format!("{to}from = {{ env = \"BCODE_NOT_SET\" }}")),
        (
            "one",
            format!("{to}from = {{ file = \"/does/not/exist\" }}"),
        ),
        (
            "one",
            format!("{to}from = {{ command = \"x\", env = \"HOME\" }}"),
        ),
        ("one", "from = { env = \"HOME\" }".to_owned()),
        (
            "one",
            "from = { env = \"HOME\" }\nto = { env = \"A B\" }".to_owned(),
        ),
        (
            "one",
            "from = { env = \"HOME\" }\nto = { file = \"/etc/x\" }".to_owned(),
        ),
        (
            "one",
            "from = { env = \"HOME\" }\nto = { git = \"x\\\"y\" }".to_owned(),
        ),
        ("a/b", good.clone()),
        ("github", good.clone()),
    ] {
        assert!(read(name, &text).is_err(), "{name}: {text}");
    }
    assert!(read("one", "enabled = false").expect("disabled").is_empty());
}

#[test]
fn what_is_about_this_computer_stays_here() {
    let mut settings: Table = r#"
        [state]
        root = "/here"
        [agent.build]
        accent = "x"
        [plugins.config."bcode.machines"]
        copy_of = "base"
        [plugins.config.other]
        kept = true
    "#
    .parse()
    .expect("toml");
    only_portable(&mut settings, None);
    let text = toml::to_string(&settings).expect("text");
    assert!(text.contains("accent") && text.contains("kept"));
    assert!(!text.contains("/here") && !text.contains("machines"));
}

#[test]
fn portable_settings_strip_owner_feedback_secrets_and_point_device_at_machine_identity() {
    let mut settings: Table = r#"
        [plugins.config."bcode.feedback"]
        machine = "laptop"
        include_transcript = true
        [plugins.config."bcode.feedback".remote]
        url = "https://broker.example"
        device = "~/.config/bcode/auth-broker-owner.json"
        token = "owner-secret"
        token_file = "~/.config/bcode/owner-token"
    "#
    .parse()
    .expect("toml");
    only_portable(&mut settings, Some("https://BROKER.EXAMPLE:443/"));
    let feedback = settings["plugins"]["config"]["bcode.feedback"]
        .as_table()
        .expect("feedback table");
    assert!(feedback.get("machine").is_none());
    assert_eq!(feedback["include_transcript"].as_bool(), Some(true));
    let remote = feedback["remote"].as_table().expect("remote table");
    assert!(remote.get("token").is_none());
    assert!(remote.get("token_file").is_none());
    assert_eq!(
        remote["device"].as_str(),
        Some("~/.config/bcode/auth-broker-device.json")
    );

    // Without a matching broker, remove the entire `remote` table so the machine cleanly falls
    // back to its local feedback store instead of failing on missing auth.
    let mut other: Table = r#"
        [plugins.config."bcode.feedback"]
        include_transcript = false
        [plugins.config."bcode.feedback".remote]
        url = "https://other.example"
        device = "~/.config/bcode/auth-broker-owner.json"
    "#
    .parse()
    .expect("toml");
    only_portable(&mut other, Some("https://broker.example"));
    let fb = other["plugins"]["config"]["bcode.feedback"]
        .as_table()
        .expect("feedback table");
    assert!(
        fb.get("remote").is_none(),
        "non-broker remote table must be omitted instead of left without auth"
    );

    let mut no_broker: Table = r#"
        [plugins.config."bcode.feedback".remote]
        url = "https://broker.example"
        token_file = "~/.config/bcode/owner-token"
    "#
    .parse()
    .expect("toml");
    only_portable(&mut no_broker, None);
    let fb = no_broker["plugins"]["config"]["bcode.feedback"]
        .as_table()
        .expect("feedback table");
    assert!(
        fb.get("remote").is_none(),
        "remote table must be omitted when no broker credential is provisioned"
    );
}

#[tokio::test]
async fn settings_that_were_changed_there_are_held_back() {
    use crate::find::tests::{Fake, Fakes, machine};
    let home = Home::new();
    let fakes = Fakes::new([(
        "one",
        Fake {
            // The command follows as `$0`.
            reach: vec![
                "-c".to_owned(),
                format!(
                    "HOME='{}' SHELL=/bin/sh; export HOME SHELL; eval \"$0\"",
                    home.0.path().display()
                ),
            ],
            ..Fake::default()
        },
    )]);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let machine = machine("a", "web");
    let share = |settings: &str| Share {
        configuration: Some(Configuration {
            settings: settings.to_owned(),
            ..Configuration::default()
        }),
        ..Share::default()
    };
    let settings = ".config/bcode/bcode.toml";
    assert_eq!(
        share("one = 1")
            .send(provider, &machine, &Agreed::nothing())
            .await,
        Ok(true)
    );
    assert_eq!(home.read(settings), "one = 1");
    fs::write(home.path(settings), "mine = 1").expect("edit");
    let edited = share("two = 2").changed(provider, &machine, &[]).await;
    let edited = edited.expect("changed").all();
    let only = |path: &str| Agreed::Only([path.to_owned()].into());
    // Each time, until they are replaced.
    for _ in 0..2 {
        assert_eq!(
            share("two = 2")
                .send(provider, &machine, &Agreed::nothing())
                .await,
            Ok(false)
        );
        assert_eq!(home.read(settings), "mine = 1");
    }
    assert_eq!(
        share("two = 2")
            .send(provider, &machine, &only("other"))
            .await,
        Ok(false)
    );
    assert_eq!(home.read(settings), "mine = 1");
    assert_eq!(
        share("two = 2")
            .send(provider, &machine, &only(&edited[0]))
            .await,
        Ok(true)
    );
    assert_eq!(home.read(settings), "two = 2");
}

#[test]
fn checksums_are_those_of_the_program() {
    for data in [&b""[..], b"a", b"it's\n", &[0xff; 300], &vec![7; 70_000]] {
        let home = Home::new();
        assert_eq!(home.sh("cksum", data).trim_end(), cksum(data));
    }
}

#[tokio::test]
async fn only_what_was_changed_there_is_told() {
    let source = tempfile::tempdir().expect("directory");
    let skills = source.path().join("skills");
    fs::create_dir_all(skills.join("a b")).expect("skills");
    let skill = skills.join("a b/SKILL.md");
    fs::write(&skill, "one").expect("skill");
    fs::write(skills.join("same"), "same").expect("skill");
    let own = source.path().join("AGENTS.md");
    fs::write(&own, "Mine.").expect("own");
    let share = Share {
        configuration: Some(Configuration {
            settings: "one = 1".to_owned(),
            entries: vec![skills, own.clone()],
            ..Configuration::default()
        }),
        ..everything()
    };
    let home = Home::new();
    let write = |path: &str, text: &str| {
        let path = home.path(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        fs::write(path, text).expect("file");
    };
    let nothing = Changed::default();
    assert_eq!(home.changed(&share), nothing);
    // What was there before Bcode sent anything counts, unless it is the same.
    write(".config/bcode/skills/a b/SKILL.md", "theirs");
    write(".config/bcode/skills/same", "same");
    write(".config/bcode/skills/other", "is not touched");
    write(".secret/it's", "theirs");
    let skill_there = "~/.config/bcode/skills/a b/SKILL.md".to_owned();
    let secret = "~/.secret/it's".to_owned();
    let changed = home.changed(&share);
    assert_eq!(changed.configuration, std::slice::from_ref(&skill_there));
    assert_eq!(changed.credentials, std::slice::from_ref(&secret));

    home.send(&share).await;
    assert_eq!(home.changed(&share), nothing);
    // Neither does it when it only changed here.
    fs::write(&skill, "two").expect("skill");
    fs::write(&own, "Mine, too.").expect("own");
    assert_eq!(home.changed(&share), nothing);
    home.send(&share).await;
    assert_eq!(home.changed(&share), nothing);

    // Whatever is sent, also when it is no longer.
    write(".config/bcode/skills/a b/SKILL.md", "edited");
    write(".config/bcode/skills/new", "made there");
    write(".config/bcode/bcode.toml", "edited = 1");
    write(".config/bcode/AGENTS.md", "edited");
    write(".secret/it's", "edited");
    let edited = [
        "~/.config/bcode/AGENTS.md".to_owned(),
        "~/.config/bcode/bcode.toml".to_owned(),
        skill_there,
        "~/.config/bcode/skills/new".to_owned(),
    ];
    for share in [&share, &Share::default()] {
        let mut changed = home.changed(share);
        changed.configuration.sort();
        assert_eq!(changed.configuration, edited);
        assert_eq!(changed.credentials, std::slice::from_ref(&secret));
        assert_eq!(changed.files, Vec::<String>::new());
    }
    // A sign-in beside the one that was sent is taken away with it.
    home.send(&share).await;
    let hosts = home.read(".config/gh/hosts.yml");
    write(
        ".config/gh/hosts.yml",
        &format!("{hosts}ghe.example:\n    oauth_token: other\n"),
    );
    let changed = home.changed(&share).credentials;
    assert!(
        matches!(&changed[..], [one] if one.ends_with("/.config/gh/hosts.yml")),
        "{changed:?}"
    );
}

#[test]
fn what_only_one_command_was_given_is_told_apart() {
    let source = tempfile::tempdir().expect("directory");
    let file = source.path().join("layer.toml");
    fs::write(&file, "[a]\nfrom_file = 1\n").expect("layer");
    let usual = MachinesConfig::default();
    let config = MachinesConfig {
        config: vec![file],
        ..MachinesConfig::default()
    };
    let overrides = ConfigLoadOverrides {
        env_config_toml: Some(
            "[a]\nrules = [\"one\"]\n[state]\nhere = 1\n[plugins.config.\"bcode.machines\"]\nx = 1"
                .to_owned(),
        ),
        ..ConfigLoadOverrides::default()
    };
    let given = given_by(&overrides, &config, &usual).expect("given");
    let given: Table = given.parse().expect("TOML");
    let a: Table = "from_file = 1\nrules = [\"one\"]".parse().expect("TOML");
    assert_eq!(given["a"], Value::Table(a));
    assert!(!given.contains_key("state"));
    let nothing = given_by(&ConfigLoadOverrides::default(), &usual, &usual);
    assert_eq!(nothing, Ok(String::new()));
}

#[test]
fn settings_are_named_without_their_values() {
    let names =
        setting_names("one = \"secret\"\n[a.\"b c\"]\nkey = \"secret\"\n[[rules]]\nx = 1\n");
    assert_eq!(names, ["a.\"b c\".key", "one", "rules"]);
    assert_eq!(setting_names(""), Vec::<String>::new());
}

#[tokio::test]
async fn settings_of_one_machine_alone_stay_with_it() {
    let read = async |layers: &[&str]| {
        let config = MachinesConfig {
            inherit: Some(false),
            git_author: Some(false),
            github: Some(config::GithubSignIn::None),
            ..MachinesConfig::default()
        };
        let share = Share::read(&config, &[], layers, Copies::default())
            .await
            .expect("share");
        let settings = share
            .configuration
            .map_or_else(String::new, |it| it.settings);
        settings.parse::<Table>().expect("TOML")
    };
    assert_eq!(read(&["", ""]).await, Table::new());
    let both = read(&["[a]\none = 1\ntwo = 1", "[a]\ntwo = 2"]).await;
    assert_eq!(both, "[a]\none = 1\ntwo = 2".parse().expect("TOML"));
}

#[tokio::test]
async fn settings_that_nobody_noted_only_go_away_when_the_user_agrees() {
    use crate::find::tests::{Fake, Fakes, machine};
    let home = Home::new();
    let fakes = Fakes::new([(
        "one",
        Fake {
            machines: vec![machine("a", "web")],
            reach: vec![
                "-c".to_owned(),
                format!(
                    "HOME='{}' SHELL=/bin/sh; export HOME SHELL; eval \"$0\"",
                    home.0.path().display()
                ),
            ],
            ..Fake::default()
        },
    )]);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let machine = machine("a", "web");
    let share = |settings: &str, may_drop_settings| Share {
        configuration: Some(Configuration {
            settings: settings.to_owned(),
            ..Configuration::default()
        }),
        may_drop_settings,
        ..Share::default()
    };
    let old = "value = 1\n[a]\nsame = [1]\nrules = [1, 2]\n[a.\"b.c\"]\nd = 1\n";
    let new = "value = 2\n[a]\nsame = [1, 3]\nrules = [1]\n";
    let nothing = Agreed::nothing();
    let sent = share(old, false).send(provider, &machine, &nothing).await;
    assert_eq!(sent, Ok(true));
    let there = || home.read(".config/bcode/bcode.toml");

    let unsure = share(new, true);
    let changed = unsure
        .changed(provider, &machine, &[])
        .await
        .expect("changed");
    let names = ["the setting a.\"b.c\"", "the setting a.rules"];
    let mut told = changed.all();
    told.sort();
    assert_eq!(told, names);
    // Opening the machine asks nobody.
    assert_eq!(unsure.send(provider, &machine, &nothing).await, Ok(false));
    assert_eq!(there(), old);
    let agreed = Agreed::Only(names.map(str::to_owned).into());
    assert_eq!(unsure.send(provider, &machine, &agreed).await, Ok(true));
    assert_eq!(there(), new);
    // Where it is known what the machine was given, the rest is the user's to remove.
    let sent = share("value = 2", false)
        .send(provider, &machine, &nothing)
        .await;
    assert_eq!(sent, Ok(true));
}
