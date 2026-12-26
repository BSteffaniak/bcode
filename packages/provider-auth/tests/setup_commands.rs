//! What the setup commands write must be usable for a request, whatever was selected before.

use bcode_config::{
    AuthMode, ConfigEnvironmentSnapshot, ConfigError, OpenAiCompatibleAuthConfigUpdate, SetupResult,
};
use bcode_model::ProviderRequestContext;
use bcode_provider_auth::{ProviderRequestContextResolution, try_resolve_provider_request_context};
use std::path::Path;

/// Selects an account, a pool and an external account of `example.provider`.
const EVERY_SECTION: &str = include_str!("../../config/src/setup/every-section.toml");

const CONTEXT: &str = r#"
[contexts]
active = "work"

[contexts.entries.work.model]
provider_plugin_id = "example.provider"
model_id = "example-model"
auth_profile = "theirs"
auth_pool = "theirs"

[contexts.entries.work.auth.profiles.theirs]
backend = "sshenv"
owner_plugin_id = "example.provider"

[contexts.entries.work.auth.pools.theirs]
provider_plugin_id = "example.provider"
profiles = ["theirs"]
"#;

fn login(provider: &'static str, vault: &Path) -> Result<SetupResult, ConfigError> {
    bcode_config::set_openai_compatible_sshenv_auth_method(OpenAiCompatibleAuthConfigUpdate {
        provider,
        profile: provider.to_owned(),
        vault: vault.to_owned(),
        model_id: Some("model".to_owned()),
        mode: AuthMode::ApiKey,
        method: "api_key",
        base_url: None,
    })
}

/// Resolve a request with the file as the only configuration.
fn request(file: &Path) -> Result<ProviderRequestContext, ConfigError> {
    let config = bcode_config::load_config_from_paths(&[file.to_owned()])?;
    let environment = ConfigEnvironmentSnapshot::isolated(file.parent().unwrap());
    let selection = config.resolved_model_selection_with_environment(&environment);
    try_resolve_provider_request_context(ProviderRequestContextResolution {
        config: &config,
        selection,
    })
}

// One test, because the commands find their files through process-wide variables.
#[test]
fn every_setup_command_leaves_a_configuration_that_answers_requests() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("bcode.toml");
    let vault = temp.path().join("auth.sshenv");
    // SAFETY: this is the only test of this process, and no other thread is running.
    unsafe {
        std::env::set_var("BCODE_CONFIG", &file);
        std::env::set_var("BCODE_STATE_DIR", temp.path().join("state"));
        let registry = temp.path().join("subscriptions.json");
        std::env::set_var("BCODE_AUTH_SUBSCRIPTIONS", registry);
    }
    type Command<'a> = (&'a str, &'a dyn Fn() -> Result<SetupResult, ConfigError>);
    let commands: [Command<'_>; 3] = [
        ("openai", &|| login("openai", &vault)),
        ("xai", &|| login("xai", &vault)),
        ("bedrock-aws", &|| {
            bcode_config::set_bedrock_model_profile("bedrock", "model", None, None, None, &[])
        }),
    ];

    // Switching only the provider is what used to be refused.
    let external = "external_auth_binding = \"sha256:example\"\n";
    let accounts = EVERY_SECTION.replace(external, "");
    let switched = accounts.replace("'example.provider' #", "'bcode.bedrock' #");
    std::fs::write(&file, switched).unwrap();
    assert!(request(&file).is_err());

    let with_context = format!("{EVERY_SECTION}{CONTEXT}");
    for before in ["", EVERY_SECTION, &accounts, &with_context] {
        for (account, command) in commands {
            std::fs::write(&file, before).unwrap();
            let notes = command().unwrap().selection_notes;
            let context = request(&file).unwrap();
            let expected = if before == with_context {
                bcode_config::contexts::qualify("work", account).unwrap()
            } else {
                account.to_owned()
            };
            assert_eq!(context.auth_profile, Some(expected), "{notes:?}");
            assert!(context.auth.is_some());
            assert_eq!(context.auth_pool, None);
            assert_eq!(context.external_auth_binding, None);
        }
    }

    // One command after another, in every order.
    for (_, first) in commands {
        for (_, second) in commands {
            std::fs::write(&file, EVERY_SECTION).unwrap();
            first().unwrap();
            second().unwrap();
            request(&file).unwrap();
        }
    }
}
