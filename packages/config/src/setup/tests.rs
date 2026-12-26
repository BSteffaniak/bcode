use super::*;
use std::fs;

const EVERY_SECTION: &str = include_str!("every-section.toml");

/// Contexts whose selected entry replaces the file's own `model` and `auth`.
const CONTEXTS: &str = r#"
[contexts]
active = "work" # office hours

[contexts.entries.work]
label = "Work"

[contexts.entries.work.model]
# Context model.
model_id = "work-model"

[contexts.entries.work.auth.profiles.existing]
backend = "sshenv" # context account

[contexts.entries.home.model]
model_id = "home-model"
"#;

fn with_contexts() -> String {
    format!("{EVERY_SECTION}{CONTEXTS}")
}

fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bcode.toml");
    fs::write(&path, text).unwrap();
    (directory, path)
}

/// Run a command and return the file and what it configures afterwards.
fn run(
    text: &str,
    command: impl FnOnce(PathBuf) -> Result<SetupResult, ConfigError>,
) -> (String, BcodeConfig) {
    let (_directory, path) = file(text);
    assert_eq!(command(path.clone()).unwrap().path, path);
    let after = fs::read_to_string(&path).unwrap();
    let config = resolve(&after, &path).unwrap();
    (after, config)
}

/// Replace each text, which must occur exactly once.
fn replaced(text: &str, replacements: &[(&str, &str)]) -> String {
    let mut text = text.to_owned();
    for (from, to) in replacements {
        assert_eq!(text.matches(from).count(), 1, "{from}");
        text = text.replace(from, to);
    }
    text
}

/// Everything except `plugins.enabled`, and the `model` and `auth` in effect, is as before.
fn assert_other_settings_kept(before: &str, after: &BcodeConfig) {
    let path = Path::new("bcode.toml");
    let before = resolve(before, path).unwrap();
    let mut after = after.clone();
    after.plugins.enabled.clone_from(&before.plugins.enabled);
    if let Some(context) = &before.active_context {
        let entry = before.contexts.as_ref().unwrap().entries[context].clone();
        let contexts = after.contexts.as_mut().unwrap();
        contexts.entries.insert(context.clone(), entry);
    }
    after.model = before.model.clone();
    after.auth = before.auth.clone();
    assert_eq!(after, before);
}

fn openai(path: PathBuf) -> Result<SetupResult, ConfigError> {
    set_openai_compatible_auth_in(
        path,
        RuntimeAuthSubscriptions::default(),
        OpenAiCompatibleAuthConfigUpdate {
            provider: "openai",
            profile: "openai".to_owned(),
            vault: PathBuf::from("/vault"),
            model_id: Some("gpt-5".to_owned()),
            mode: AuthMode::ChatGpt,
            method: "device",
            base_url: None,
        },
    )
}

fn xai(path: PathBuf) -> Result<SetupResult, ConfigError> {
    set_openai_compatible_auth_in(
        path,
        RuntimeAuthSubscriptions::default(),
        OpenAiCompatibleAuthConfigUpdate {
            provider: "xai",
            profile: "xai".to_owned(),
            vault: PathBuf::from("/vault"),
            model_id: None,
            mode: AuthMode::ApiKey,
            method: "api_key",
            base_url: Some("https://api.x.ai/v1"),
        },
    )
}

fn bedrock(path: PathBuf) -> Result<SetupResult, ConfigError> {
    set_bedrock_model_profile_in(
        path,
        RuntimeAuthSubscriptions::default(),
        "bedrock",
        "claude",
        Some("production"),
        Some("us-east-1"),
        None,
        &["claude".to_owned(), "other".to_owned()],
    )
}

const PLUGIN_LIST_END: &str = "    \"example.two\", # second\n";

#[test]
fn the_fixture_has_every_section() {
    toml::from_str::<BcodeConfig>(&with_contexts()).unwrap();
    let raw: toml::Table = toml::from_str(&with_contexts()).unwrap();
    let toml::Value::Table(sections) = toml::Value::try_from(BcodeConfig::default()).unwrap()
    else {
        panic!("configuration is a table");
    };
    for section in sections.keys().map(String::as_str) {
        assert!(raw.contains_key(section), "add [{section}] to the fixture");
    }
    assert!(raw.contains_key("composition") && raw.contains_key("contexts"));
}

const OPENAI_MAP: &[(&str, &str)] = &[
    ("access_token", "BCODE_OPENAI_CODEX_ACCESS_TOKEN"),
    ("refresh_token", "BCODE_OPENAI_CODEX_REFRESH_TOKEN"),
    ("id_token", "BCODE_OPENAI_CODEX_ID_TOKEN"),
    ("expires_at", "BCODE_OPENAI_CODEX_EXPIRES_AT"),
    ("account_id", "BCODE_OPENAI_CODEX_ACCOUNT_ID"),
];

/// The account tables a login adds under `prefix`.
fn account(prefix: &str, name: &str, scheme: &str, map: &[(&str, &str)], settings: &str) -> String {
    let table = format!("{prefix}auth.profiles.{name}");
    let mut tables = vec![format!(
        "[{table}]\nbackend = \"sshenv\"\nprovider_id = \"{name}\"\n\
         owner_plugin_id = \"bcode.openai-compatible\"\nscheme = \"{scheme}\"\n\n"
    )];
    tables.extend(map.iter().map(|(credential, variable)| {
        format!("[{table}.map.{credential}]\nenv = \"{variable}\"\n\n")
    }));
    tables.push(format!(
        "[{table}.settings]\nprovider = \"{name}\"\nprofile = \"{name}\"\n\
         vault = \"/vault\"\n{settings}\n"
    ));
    tables.concat()
}

fn model_profile(prefix: &str, name: &str, plugin: &str, model: &str, account: &str) -> String {
    format!(
        "[{prefix}model.profiles.{name}]\nprovider_plugin_id = \"{plugin}\"\n\
         model_id = \"{model}\"\nauth_profile = \"{account}\"\n\n"
    )
}

fn plugin_added(plugin: &str) -> String {
    format!("{PLUGIN_LIST_END}    \"{plugin}\",\n")
}

const OLD_PROVIDER: &str = "provider_plugin_id = 'example.provider' #";
/// The selection in the fixture, which belongs to `example.provider`.
const OLD_SELECTION: &str = "model_id = \"example-model\"\nauth_profile = \"example\"\n\
    auth_pool = 'example-pool'\nexternal_auth_binding = \"sha256:example\"\n";

fn selection(model: &str, account: &str) -> String {
    format!("model_id = \"{model}\"\nauth_profile = \"{account}\"\n")
}

#[test]
fn openai_login_changes_only_its_keys() {
    let (after, config) = run(EVERY_SECTION, openai);
    let plugin = "bcode.openai-compatible";
    let expected = replaced(
        EVERY_SECTION,
        &[
            (PLUGIN_LIST_END, &plugin_added(plugin)),
            (
                OLD_PROVIDER,
                "provider_plugin_id = \"bcode.openai-compatible\" #",
            ),
            (OLD_SELECTION, &selection("gpt-5", "openai")),
            (
                "[judgement]\n",
                &(model_profile("", "openai", plugin, "gpt-5", "openai") + "[judgement]\n"),
            ),
            (
                "[auth.bindings.example]\n",
                &(account("", "openai", "device", OPENAI_MAP, "mode = \"chatgpt\"\n")
                    + "[auth.bindings.example]\n"),
            ),
            (
                "[onboarding]\n",
                "[auth.openai]\nbackend = \"sshenv\"\nmode = \"chatgpt\"\nprofile = \"openai\"\n\
                 vault = \"/vault\"\n\n[onboarding]\n",
            ),
        ],
    );
    assert_eq!(after, expected);
    assert_other_settings_kept(EVERY_SECTION, &config);
    let selection = &config.model.profiles["openai"];
    assert_eq!(selection.auth_profile.as_deref(), Some("openai"));
    assert_eq!(config.auth.openai.unwrap().mode, AuthMode::ChatGpt);
}

#[test]
fn xai_login_changes_only_its_keys() {
    let (after, config) = run(EVERY_SECTION, xai);
    let plugin = "bcode.openai-compatible";
    let expected = replaced(
        EVERY_SECTION,
        &[
            (PLUGIN_LIST_END, &plugin_added(plugin)),
            (
                OLD_PROVIDER,
                "provider_plugin_id = \"bcode.openai-compatible\" #",
            ),
            (OLD_SELECTION, &selection("example-model", "xai")),
            (
                "[judgement]\n",
                &(model_profile("", "xai", plugin, "example-model", "xai") + "[judgement]\n"),
            ),
            (
                "[auth.bindings.example]\n",
                &(account("", "xai", "api_key", XAI_MAP, XAI_SETTINGS)
                    + "[auth.bindings.example]\n"),
            ),
        ],
    );
    assert_eq!(after, expected);
    assert_other_settings_kept(EVERY_SECTION, &config);
}

const XAI_MAP: &[(&str, &str)] = &[("api_key", "BCODE_XAI_API_KEY")];
const XAI_SETTINGS: &str = "mode = \"api_key\"\nbase_url = \"https://api.x.ai/v1\"\n";

/// The tables Bedrock setup adds to `model.profiles` and `auth.profiles`.
fn bedrock_tables(prefix: &str) -> (String, String) {
    (
        format!(
            "{}[{prefix}model.profiles.bedrock.settings]\nregion = \"us-east-1\"\n\
             models = \"claude,other\"\n\n",
            model_profile(prefix, "bedrock", BEDROCK_PLUGIN, "claude", "bedrock-aws")
        ),
        format!(
            "[{prefix}auth.profiles.bedrock-aws]\nbackend = \"aws_default_chain\"\n\
             scheme = \"aws_default_chain\"\n\n[{prefix}auth.profiles.bedrock-aws.settings]\n\
             profile = \"production\"\nregion = \"us-east-1\"\n\n"
        ),
    )
}

#[test]
fn bedrock_setup_changes_only_its_keys() {
    let (after, config) = run(EVERY_SECTION, bedrock);
    let (model, account) = bedrock_tables("");
    let expected = replaced(
        EVERY_SECTION,
        &[
            (PLUGIN_LIST_END, &plugin_added(BEDROCK_PLUGIN)),
            (OLD_PROVIDER, "provider_plugin_id = \"bcode.bedrock\" #"),
            (OLD_SELECTION, &selection("claude", "bedrock-aws")),
            (
                "settings = { tier = \"flex\" }\n",
                "settings = { tier = \"flex\" }\nprofile = \"bedrock\"\n",
            ),
            ("[judgement]\n", &(model + "[judgement]\n")),
            (
                "[auth.bindings.example]\n",
                &(account + "[auth.bindings.example]\n"),
            ),
        ],
    );
    assert_eq!(after, expected);
    assert_other_settings_kept(EVERY_SECTION, &config);
}

#[test]
fn commands_edit_the_selected_context_and_nothing_else() {
    let before = with_contexts();
    let scope = "contexts.entries.work.";
    let existing = "[contexts.entries.work.auth.profiles.existing]\n";
    let home = "[contexts.entries.home.model]\n";
    let compatible = "bcode.openai-compatible";
    let work_model = "model_id = \"work-model\"\n";

    let (after, config) = run(&before, openai);
    let expected = replaced(
        &before,
        &[
            (PLUGIN_LIST_END, &plugin_added(compatible)),
            (
                work_model,
                "model_id = \"gpt-5\"\nprovider_plugin_id = \"bcode.openai-compatible\"\n\
                 auth_profile = \"openai\"\n",
            ),
            (
                existing,
                &(model_profile(scope, "openai", compatible, "gpt-5", "openai") + existing),
            ),
            (
                home,
                &(account(
                    scope,
                    "openai",
                    "device",
                    OPENAI_MAP,
                    "mode = \"chatgpt\"\n",
                ) + home),
            ),
        ],
    );
    assert_eq!(after, expected);
    assert_other_settings_kept(&before, &config);
    // The login is in effect, which it is not when it is written beside the contexts.
    let account_id = crate::contexts::qualify("work", "openai").unwrap();
    assert!(config.auth.profiles.contains_key(&account_id));
    assert_eq!(config.model.auth_profile, Some(account_id));
    assert_eq!(config.model.model_id.as_deref(), Some("gpt-5"));

    let (after, config) = run(&before, xai);
    let expected = replaced(
        &before,
        &[
            (PLUGIN_LIST_END, &plugin_added(compatible)),
            (
                work_model,
                "model_id = \"work-model\"\nprovider_plugin_id = \"bcode.openai-compatible\"\n\
                 auth_profile = \"xai\"\n",
            ),
            (
                existing,
                &(model_profile(scope, "xai", compatible, "work-model", "xai") + existing),
            ),
            (
                home,
                &(account(scope, "xai", "api_key", XAI_MAP, XAI_SETTINGS) + home),
            ),
        ],
    );
    assert_eq!(after, expected);
    assert_other_settings_kept(&before, &config);

    let (after, config) = run(&before, bedrock);
    let (model, account) = bedrock_tables(scope);
    for added in [&model, &account] {
        assert!(after.contains(added.as_str()), "{after}");
    }
    let mut lines = after.lines();
    for line in before.lines().filter(|line| *line != work_model.trim_end()) {
        assert!(lines.any(|other| other == line), "lost {line:?}");
    }
    assert_other_settings_kept(&before, &config);
    assert_eq!(config.model.profile.as_deref(), Some("bedrock"));
}

#[test]
fn contexts_without_a_selection_leave_the_global_settings_in_effect() {
    let before = with_contexts().replace("active = \"work\" # office hours\n", "");
    let (after, config) = run(&before, openai);
    assert!(after.contains("\n[auth.openai]\n"));
    assert!(after.ends_with(&CONTEXTS.replace("active = \"work\" # office hours\n", "")));
    assert_other_settings_kept(&before, &config);
}

#[test]
fn repeating_a_command_changes_nothing() {
    for command in [openai, xai, bedrock] {
        let (first, _) = run(EVERY_SECTION, command);
        let (second, _) = run(&first, command);
        assert_eq!(first, second);
    }
}

#[test]
fn a_missing_file_is_created() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("new/bcode.toml");
    openai(path.clone()).unwrap();
    let config = resolve(&fs::read_to_string(&path).unwrap(), &path).unwrap();
    assert!(config.plugins.enabled.contains(OPENAI_COMPATIBLE_PLUGIN));
    assert_eq!(config.model.model_id.as_deref(), Some("gpt-5"));
}

#[test]
fn plugins_from_a_composition_profile_stay_enabled() {
    let before = "[composition]\nactive_profile = \"a\"\n\
        [composition.profiles.a.patch.plugins]\nenabled = [\"example.one\"]\n";
    let (after, config) = run(before, bedrock);
    assert!(after.starts_with(before));
    assert!(config.plugins.enabled.contains("example.one"));
    assert!(config.plugins.enabled.contains(BEDROCK_PLUGIN));
}

#[test]
fn an_existing_account_keeps_what_the_command_was_not_given() {
    let account = |provider: &str| {
        format!(
            "[auth.profiles.openai]\nbackend = \"sshenv\"\nprovider_id = \"{provider}\"\n\
             [auth.profiles.openai.map.api_key]\nenv = \"KEY\"\n\
             [auth.profiles.openai.settings]\nbase_url = \"https://proxy.example\"\n\
             device_seal = \"off\"\n"
        )
    };
    let (_, config) = run(&account("openai"), openai);
    let settings = &config.auth.profiles["openai"].settings;
    assert_eq!(settings["base_url"], "https://proxy.example");
    assert_eq!(settings["device_seal"], "off");
    // Credentials of the previous login method are no longer mapped.
    assert!(!config.auth.profiles["openai"].map.contains_key("api_key"));

    // The endpoint of another provider must not receive the new credential.
    let (_, config) = run(&account("xai"), openai);
    let settings = &config.auth.profiles["openai"].settings;
    assert!(!settings.contains_key("base_url"));
}

#[test]
fn a_file_that_does_not_load_is_not_overwritten() {
    for (broken, reason) in [
        (
            "[model]\nmodel_id = secret-value\n",
            "line 2 is not valid TOML",
        ),
        (
            "[model]\nreasoning_effort = \"secret-value\"\n",
            "not a valid",
        ),
    ] {
        for command in [openai, xai, bedrock] {
            let (directory, path) = file(broken);
            let error = command(path.clone()).unwrap_err();
            assert!(matches!(error, ConfigError::NotEditable { .. }));
            let message = error.to_string();
            assert!(message.contains(reason), "{message}");
            assert!(!message.contains("secret-value"), "{message}");
            assert_eq!(fs::read_to_string(&path).unwrap(), broken);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        }
    }
}

#[test]
fn a_read_only_file_gives_a_clear_message() {
    for command in [openai, xai, bedrock] {
        let (directory, path) = file(EVERY_SECTION);
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
        let error = command(path.clone()).unwrap_err();
        assert!(matches!(error, ConfigError::ReadOnly { .. }));
        let message = error.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("read-only"), "{message}");
        assert!(message.contains("Nix"), "{message}");
        assert_eq!(fs::read_to_string(&path).unwrap(), EVERY_SECTION);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}

/// Run a command on a selection and return its notes and the resulting model settings.
fn select(
    text: &str,
    command: impl FnOnce(PathBuf) -> Result<SetupResult, ConfigError>,
) -> (Vec<String>, ModelConfig) {
    let (_directory, path) = file(text);
    let notes = command(path.clone()).unwrap().selection_notes;
    let config = resolve(&fs::read_to_string(&path).unwrap(), &path).unwrap();
    (notes, config.model)
}

/// Accounts and pools of the OpenAI-compatible plugin (`mine`) and of another one (`theirs`).
const OWNERS: &str = r#"
[auth.profiles.mine]
backend = "sshenv"
owner_plugin_id = "bcode.openai-compatible"
[auth.profiles.theirs]
backend = "sshenv"
owner_plugin_id = "example.provider"
[auth.profiles.unowned]
backend = "sshenv"
[auth.pools.mine]
provider_plugin_id = "bcode.openai-compatible"
profiles = ["mine"]
[auth.pools.unowned]
profiles = ["mine"]
[auth.pools.theirs]
provider_plugin_id = "example.provider"
profiles = ["theirs"]
[auth.pools.mixed]
profiles = ["mine", "theirs"]
[auth.pools.empty]
"#;

#[test]
fn only_accounts_and_pools_of_the_selected_plugin_stay_selected() {
    for (before, account, pool) in [
        ("auth_profile = 'mine'", Some("mine"), None),
        ("auth_pool = 'mine'", None, Some("mine")),
        ("auth_pool = 'unowned'", None, Some("unowned")),
        (
            "auth_profile = 'mine'\nauth_pool = 'theirs'",
            Some("mine"),
            None,
        ),
        (
            "auth_profile = 'theirs'\nauth_pool = 'mine'",
            Some("xai"),
            Some("mine"),
        ),
        ("auth_profile = 'theirs'", Some("xai"), None),
        ("auth_profile = 'missing'", Some("xai"), None),
        ("auth_pool = 'theirs'", Some("xai"), None),
        ("auth_pool = 'mixed'", Some("xai"), None),
        ("auth_pool = 'empty'", Some("xai"), None),
        ("auth_pool = 'missing'", Some("xai"), None),
        // Without an owner, the provider the account was used with decides.
        ("auth_profile = 'unowned'", Some("xai"), None),
        (
            "auth_profile = 'unowned'\nprovider_plugin_id = 'bcode.openai-compatible'",
            Some("unowned"),
            None,
        ),
        ("", Some("xai"), None),
    ] {
        let (notes, model) = select(&format!("[model]\n{before}\n{OWNERS}"), xai);
        assert_eq!(model.auth_profile.as_deref(), account, "{before}");
        assert_eq!(model.auth_pool.as_deref(), pool, "{before}");
        assert!(!notes.is_empty(), "{before}");
    }
}

#[test]
fn the_result_tells_what_happened_to_the_selection() {
    let replaced = "auth_profile = 'theirs'\nauth_pool = 'theirs'";
    let (notes, _) = select(&format!("[model]\n{replaced}\n{OWNERS}"), xai);
    assert_eq!(
        notes,
        [
            "Account pool 'theirs' is not usable with bcode.openai-compatible and is no longer selected.",
            "Account 'xai' is selected instead of 'theirs', which is not usable with bcode.openai-compatible.",
        ]
    );
    let (notes, _) = select(&format!("[model]\nauth_profile = 'mine'\n{OWNERS}"), xai);
    assert_eq!(notes, ["Account 'mine' stays selected."]);
    // In a context the notes use the names the file uses.
    let context = OWNERS.replace("[auth.", "[contexts.entries.a.auth.");
    let context = format!(
        "[contexts]\nactive = 'a'\n[contexts.entries.a.model]\nauth_pool = 'theirs'\n{context}"
    );
    let (notes, model) = select(&context, xai);
    assert!(notes[0].starts_with("Account pool 'theirs' is not usable"));
    assert_eq!(notes[1], "Account 'xai' is selected.");
    assert_eq!(model.auth_pool, None);
}

#[test]
fn openai_login_leaves_an_unselected_account_to_the_automatic_pool() {
    let (_, model) = select(OWNERS, openai);
    assert_eq!((model.auth_profile, model.auth_pool), (None, None));
    let foreign = format!("[model]\nauth_pool = 'theirs'\n{OWNERS}");
    for (command, account) in [
        (openai as fn(_) -> _, "openai"),
        (bedrock as fn(_) -> _, "bedrock-aws"),
    ] {
        let (_, model) = select(&foreign, command);
        assert_eq!(model.auth_profile.as_deref(), Some(account));
        assert_eq!(model.auth_pool, None);
    }
}

#[test]
fn a_model_profile_of_another_provider_does_not_stay_in_effect() {
    let (first, _) = run("", bedrock);
    let (notes, model) = select(&first, openai);
    assert_eq!(model.profile, None);
    assert!(notes[0].contains("Model profile 'bedrock'"), "{notes:?}");

    // One of the same plugin keeps its own pool, which the new account must not join.
    let own = "[model]\nprofile = 'p'\n[model.profiles.p]\n\
        provider_plugin_id = 'bcode.openai-compatible'\nauth_pool = 'mine'\n";
    let (_, model) = select(&format!("{own}{OWNERS}"), xai);
    assert_eq!(model.profile.as_deref(), Some("p"));
    assert_eq!(model.auth_profile, None);
}

#[test]
fn a_registered_account_of_the_plugin_stays_selected() {
    let mut runtime = RuntimeAuthSubscriptions::default();
    for (name, owner) in [
        ("mine", OPENAI_COMPATIBLE_PLUGIN),
        ("theirs", "example.provider"),
    ] {
        let account = crate::RuntimeAuthProfile {
            owner_plugin_id: owner.to_owned(),
            ..Default::default()
        };
        runtime.profiles.insert(name.to_owned(), account);
    }
    for (selected, expected) in [("mine", "mine"), ("theirs", "xai")] {
        let (_, model) = select(&format!("[model]\nauth_profile = '{selected}'\n"), |path| {
            set_openai_compatible_auth_in(
                path,
                runtime.clone(),
                OpenAiCompatibleAuthConfigUpdate {
                    provider: "xai",
                    profile: "xai".to_owned(),
                    vault: PathBuf::from("/vault"),
                    model_id: None,
                    mode: AuthMode::ApiKey,
                    method: "api_key",
                    base_url: None,
                },
            )
        });
        assert_eq!(model.auth_profile.as_deref(), Some(expected));
    }
}

#[test]
fn a_foreign_selection_from_a_composition_profile_is_reported() {
    let before = format!(
        "[composition]\nactive_profile = 'a'\n\
         [composition.profiles.a.patch.model]\nauth_pool = 'theirs'\n{OWNERS}"
    );
    for command in [openai, xai, bedrock] {
        let (_directory, path) = file(&before);
        let message = command(path.clone()).unwrap_err().to_string();
        assert!(message.contains("composition profile"), "{message}");
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }
}

/// These values were lost, or made the file invalid, when a command wrote the file anew.
#[test]
fn reasoning_nested_settings_and_accents_survive_every_command() {
    for text in [EVERY_SECTION.to_owned(), with_contexts()] {
        let before: toml::Value = toml::from_str(&text).unwrap();
        for command in [openai, xai, bedrock] {
            let (after, config) = run(&text, command);
            let after: toml::Value = toml::from_str(&after).unwrap();
            assert_eq!(after["model"]["reasoning"], before["model"]["reasoning"]);
            assert_eq!(
                after["model"]["profiles"]["example"],
                before["model"]["profiles"]["example"]
            );
            assert_eq!(
                after["model"]["default_thinking_level"].as_str(),
                Some("low")
            );
            assert_eq!(after["plugins"]["config"], before["plugins"]["config"]);
            assert_eq!(config.agent["build"].accent.as_deref(), Some("#112233"));
        }
    }
}
