//! Setup commands with a read-only configuration behind a symbolic link, as Nix makes it: the
//! choice goes to state and the next request uses it.
#![cfg(unix)]

use bcode_config::startup::{self, SelectionOrigin, StartupSelection};
use bcode_config::{ConfigError, ProcessConfigEnvironment, SavedInState, SetupResult};
use bcode_model::ProviderRequestContext;
use bcode_provider_auth::{ProviderRequestContextResolution, try_resolve_provider_request_context};
use std::path::{Path, PathBuf};

const CONFIGURED: &str = "# from Nix\n[worktree]\nbranch_prefix = 'me/'\n";

/// A generated file and the link to it that Bcode reads.
struct Generated {
    root: PathBuf,
    link: PathBuf,
}

impl Generated {
    fn new(root: &Path, link: PathBuf) -> Self {
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.join("generated.toml"), &link).unwrap();
        Self {
            root: root.to_owned(),
            link,
        }
    }

    /// Start with this configuration and no state.
    fn start(&self, text: &str) {
        let _ = std::fs::remove_dir_all(self.root.join("state"));
        self.configure(text, true);
    }

    fn configure(&self, text: &str, read_only: bool) {
        let file = self.root.join("generated.toml");
        let _ = std::fs::remove_file(&file);
        std::fs::write(&file, text).unwrap();
        let mut permissions = std::fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(read_only);
        std::fs::set_permissions(&file, permissions).unwrap();
    }

    fn assert_unchanged(&self, text: &str) {
        assert!(self.link.is_symlink());
        assert_eq!(std::fs::read_to_string(&self.link).unwrap(), text);
    }

    fn state_is_empty(&self) -> bool {
        !startup::path().exists() && !bcode_config::runtime_auth_subscriptions_path().exists()
    }
}

fn bedrock(profile: &str, aws_profile: Option<&str>) -> Result<SetupResult, ConfigError> {
    let models = ["model".to_owned(), "other".to_owned()];
    bcode_config::set_bedrock_model_profile(
        profile,
        "model",
        aws_profile,
        Some("eu-west-1"),
        Some("https://bedrock.example.com"),
        &models,
    )
}

fn saved(result: Result<SetupResult, ConfigError>) -> SavedInState {
    result.unwrap().saved_in_state.expect("saved in state")
}

fn request() -> ProviderRequestContext {
    let config = bcode_config::load_config().unwrap();
    let selection = config.resolved_model_selection();
    try_resolve_provider_request_context(ProviderRequestContextResolution {
        config: &config,
        selection,
    })
    .unwrap()
}

fn origin() -> SelectionOrigin {
    let config = bcode_config::load_config().unwrap();
    startup::selection_origin(&config, &ProcessConfigEnvironment)
}

fn remembers_bedrock(generated: &Generated) {
    generated.start(CONFIGURED);
    let result = saved(bedrock("work", Some("admin")));
    generated.assert_unchanged(CONFIGURED);
    assert_eq!(result.origin, SelectionOrigin::Remembered);
    let messages = result.messages().join("\n");
    for expected in [
        format!("{} is read-only", generated.link.display()),
        startup::path().display().to_string(),
        bcode_config::runtime_auth_subscriptions_path()
            .display()
            .to_string(),
        "New sessions use it.".to_owned(),
        "[auth.profiles.work-aws]".to_owned(),
    ] {
        assert!(messages.contains(&expected), "{expected} in {messages}");
    }
    let remembered = request();
    assert_eq!(remembered.auth_profile.as_deref(), Some("work-aws"));
    for (key, value) in [
        ("region", "eu-west-1"),
        ("endpoint_url", "https://bedrock.example.com"),
        ("models", "model,other"),
    ] {
        assert_eq!(
            remembered.settings.get(key).map(String::as_str),
            Some(value)
        );
    }
    let explained = startup::explain(
        &bcode_config::load_config().unwrap(),
        &ProcessConfigEnvironment,
    )
    .unwrap()
    .join("\n");
    assert!(explained.contains("saved by Bcode in"), "{explained}");
    assert!(
        explained.contains(result.declaration.trim_end()),
        "{explained}"
    );

    // The lines that the command shows select the same, without any state.
    let declared = format!("{CONFIGURED}{}", result.declaration);
    generated.start(&declared);
    assert_eq!(origin(), SelectionOrigin::Configuration);
    let from_configuration = request();
    assert_eq!(from_configuration.settings, remembered.settings);
    assert_eq!(from_configuration.auth_profile, remembered.auth_profile);
    let (declared, remembered) = (from_configuration.auth.unwrap(), remembered.auth.unwrap());
    assert_eq!(declared.backend, remembered.backend);
    assert_eq!(declared.scheme, remembered.scheme);
    for auth in [&declared, &remembered] {
        assert_eq!(auth.attributes.get("profile").unwrap(), "admin");
    }
}

fn configures_again(generated: &Generated) {
    generated.start(CONFIGURED);
    saved(bedrock("work", Some("admin")));
    saved(bedrock("work", Some("reader")));
    let auth = request().auth.unwrap();
    assert_eq!(auth.attributes.get("profile").unwrap(), "reader");

    // An account of another provider keeps its name.
    let other = StartupSelection {
        auth_profile: Some("work-aws".to_owned()),
        ..StartupSelection::new("example.provider", "model")
    };
    let before = std::fs::read(startup::path()).unwrap();
    let error = bcode_config::remember_selection(&other).unwrap_err();
    assert!(error.to_string().contains("another provider"), "{error}");
    let unknown = StartupSelection {
        auth_profile: Some("unknown".to_owned()),
        ..other
    };
    assert!(bcode_config::remember_selection(&unknown).is_err());
    assert_eq!(std::fs::read(startup::path()).unwrap(), before);
}

fn keeps_omitted_options(generated: &Generated) {
    let configure = |model: &str, region: Option<&str>| {
        let models = [model.to_owned()];
        saved(bcode_config::set_bedrock_model_profile(
            "work", model, None, region, None, &models,
        ))
    };
    generated.start(CONFIGURED);
    saved(bedrock("work", Some("admin")));
    let messages = configure("newer", None).messages().join("\n");
    assert!(
        messages.contains(&format!("Delete {}", startup::path().display())),
        "{messages}"
    );
    let kept = request();
    assert_eq!(kept.settings["region"], "eu-west-1");
    assert_eq!(kept.settings["endpoint_url"], "https://bedrock.example.com");
    // The other models belonged to the earlier command; the selected one needs no list.
    assert!(!kept.settings.contains_key("models"));
    assert_eq!(kept.auth.unwrap().attributes["profile"], "admin");
    // Older versions refuse a file with settings by its version, and read one without them.
    let file = || std::fs::read_to_string(startup::path()).unwrap();
    assert!(file().starts_with("version = 2\n"), "{}", file());
    configure("newer", Some("us-east-1"));
    assert_eq!(request().settings["region"], "us-east-1");
    generated.start(CONFIGURED);
    assert!(!configure("plain", None).needs_new_version);
    assert!(file().starts_with("version = 1\n"), "{}", file());
    assert!(!file().contains("settings"), "{}", file());
}

fn a_declared_account_keeps_its_aws_profile(generated: &Generated) {
    let declared = "[auth.profiles.work-aws]\nbackend = 'aws_default_chain'\n[auth.profiles.work-aws.settings]\nprofile = 'admin'\n";
    generated.start(declared);
    let error = bedrock("work", Some("reader")).unwrap_err().to_string();
    for expected in [
        "'admin'",
        "[auth.profiles.work-aws.settings]",
        "profile = \"reader\"",
    ] {
        assert!(error.contains(expected), "{expected} in {error}");
    }
    assert!(generated.state_is_empty());
    for same in [None, Some("admin")] {
        let result = saved(bedrock("work", same));
        assert_eq!(result.account_path, None);
        assert_eq!(request().auth.unwrap().attributes["profile"], "admin");
    }
}

fn a_damaged_choice_is_named(generated: &Generated) {
    generated.start(CONFIGURED);
    saved(bedrock("work", None));
    std::fs::write(startup::path(), "version = 9\n").unwrap();
    let config = bcode_config::load_config().unwrap();
    let path = startup::path();
    let origin = startup::selection_origin(&config, &ProcessConfigEnvironment);
    assert_eq!(origin, SelectionOrigin::Unusable { path: path.clone() });
    let error = bedrock("work", None).unwrap_err().to_string();
    for text in [origin.describe(&config), error] {
        assert!(text.contains(&path.display().to_string()), "{text}");
        assert!(text.contains("delete"), "{text}");
    }
}

fn configuration_wins(generated: &Generated) {
    let declared = "[model]\nprovider_plugin_id = 'example.provider'\nmodel_id = 'declared'\n";
    generated.start(declared);
    let result = saved(bedrock("work", None));
    assert_eq!(result.origin, SelectionOrigin::Configuration);
    let effect = result.effect();
    assert!(
        effect.contains("your configuration wins and selects example.provider / declared"),
        "{effect}"
    );
    let config = bcode_config::load_config().unwrap();
    assert_eq!(
        config.resolved_model_selection().model_id.as_deref(),
        Some("declared")
    );
    // The choice applies once the configuration no longer selects anything.
    generated.configure(CONFIGURED, true);
    assert_eq!(origin(), SelectionOrigin::Remembered);
    assert_eq!(request().auth_profile.as_deref(), Some("work-aws"));
}

fn a_context_saves_nothing(generated: &Generated) {
    let context =
        "[contexts]\nactive = 'work'\n[contexts.entries.work.model]\nmodel_id = 'declared'\n";
    generated.start(context);
    let error = bedrock("work", None).unwrap_err().to_string();
    assert!(error.contains("nothing was saved"), "{error}");
    assert!(
        error.contains("[contexts.entries.work.auth.profiles.work-aws]"),
        "{error}"
    );
    assert!(generated.state_is_empty());
    generated.assert_unchanged(context);
}

fn a_writable_file_is_edited(generated: &Generated) {
    generated.start(CONFIGURED);
    generated.configure(CONFIGURED, false);
    let result = bedrock("work", None).unwrap();
    assert_eq!(result.saved_in_state, None);
    assert_eq!(result.path, generated.link);
    assert!(generated.state_is_empty());
    let written = std::fs::read_to_string(&generated.link).unwrap();
    assert!(written.starts_with(CONFIGURED), "{written}");
    // The same command again changes nothing, so a read-only file does not matter.
    generated.configure(&written, true);
    assert_eq!(bedrock("work", None).unwrap().saved_in_state, None);
}

fn the_environment_wins(generated: &Generated) {
    generated.start(CONFIGURED);
    // SAFETY: this is the only test of this process, and no other thread is running.
    unsafe { std::env::set_var("BCODE_MODEL_PROVIDER", "example.provider") };
    let result = saved(bedrock("work", None));
    // SAFETY: as above.
    unsafe { std::env::remove_var("BCODE_MODEL_PROVIDER") };
    assert_ne!(result.origin, SelectionOrigin::Remembered);
    let effect = result.effect();
    assert!(effect.contains("BCODE_MODEL_PROVIDER"), "{effect}");
}

// One test, because the commands find their files through process-wide variables.
#[test]
fn setup_commands_save_in_state_when_the_configuration_is_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // SAFETY: this is the only test of this process, and no other thread is running.
    unsafe {
        std::env::remove_var("BCODE_CONFIG");
        std::env::remove_var("BCODE_AUTH_SUBSCRIPTIONS");
        std::env::remove_var("BCODE_AUTH_PROFILE");
        std::env::set_var("HOME", root);
        std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
        std::env::set_var("BCODE_STATE_DIR", root.join("state"));
    }
    let home = Generated::new(root, bcode_config::default_config_dir().join("bcode.toml"));
    let explicit = Generated::new(root, root.join("explicit.toml"));
    for generated in [home, explicit] {
        if generated.link.ends_with("explicit.toml") {
            // SAFETY: as above.
            unsafe { std::env::set_var("BCODE_CONFIG", &generated.link) };
        }
        remembers_bedrock(&generated);
        configures_again(&generated);
        keeps_omitted_options(&generated);
        a_declared_account_keeps_its_aws_profile(&generated);
        a_damaged_choice_is_named(&generated);
        configuration_wins(&generated);
        a_context_saves_nothing(&generated);
        a_writable_file_is_edited(&generated);
        the_environment_wins(&generated);
    }
}
