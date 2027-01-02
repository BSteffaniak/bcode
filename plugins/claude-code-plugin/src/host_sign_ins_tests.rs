//! Made-up credentials only; no process is started.
use super::*;
use bcode_claude_code::{
    Limits, NativeAuthSupport, NativeEnvironment, SettingsInheritance, SettlementSupport,
};
use std::path::PathBuf;

fn options(root: &Path) -> LaunchOptions {
    LaunchOptions {
        executable: "/isolated/claude".into(),
        expected_version: "fixture".into(),
        cwd: root.join("work"),
        config_directory: root.join("config"),
        environment: NativeEnvironment(
            [
                ("HOME", "/isolated"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "token-of-the-daemon"),
                (BASE_URL, "https://elsewhere.example"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .into(),
        ),
        billing_route: BillingRoute::NativeAccount,
        settings: SettingsInheritance::Native,
        setting_sources: Vec::new(),
        resume_session_id: None,
        append_system_prompt: None,
        settings_file: None,
        settlement_support: SettlementSupport::Unknown,
        auth_support: NativeAuthSupport::Unknown,
        limits: Limits::default(),
    }
}

fn next(kept: Option<(&str, &str)>) -> Next {
    Next {
        generation: 2,
        given: kept.map(|(id, secret)| {
            Given::Kept(
                method(id).unwrap(),
                SensitiveCredential::new(secret.into()).unwrap(),
            )
        }),
        note: None,
    }
}

fn write_settings(root: &Path, at: &str, settings: &Value) {
    let path = root.join(at);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, settings.to_string()).unwrap();
}

#[test]
fn a_kept_key_goes_over_every_other_sign_in_and_only_into_a_private_file() {
    let root = tempfile::tempdir().unwrap();
    write_settings(
        root.path(),
        "config/settings.json",
        &json!({ "apiKeyHelper": "helper", "env": {
            BASE_URL: "http://broker.example",
            "CLAUDE_CODE_USE_BEDROCK": "1",
            "EDITOR": "vi",
        }}),
    );
    write_settings(
        root.path(),
        "work/.claude/settings.local.json",
        &json!({ "env": { "AWS_PROFILE": "project" } }),
    );
    let mut options = options(root.path());
    let file = next(Some((API_KEY, "made-up-key")))
        .apply(&mut options)
        .unwrap()
        .expect("a settings file");
    assert_eq!(options.settings_file.as_deref(), Some(&*file));
    assert_eq!(options.billing_route, BillingRoute::ApiKey);
    assert_eq!(options.environment.0["HOME"], "/isolated");
    assert_eq!(options.environment.0[API_KEY_VARIABLE], "made-up-key");
    assert_eq!(options.environment.0.len(), 2);

    let settings: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        settings,
        json!({ "apiKeyHelper": "", "env": {
            "ANTHROPIC_API_KEY": "made-up-key",
            "ANTHROPIC_AUTH_TOKEN": "",
            "CLAUDE_CODE_OAUTH_TOKEN": "",
            "CLAUDE_CODE_USE_BEDROCK": "",
            "AWS_PROFILE": "",
            "ANTHROPIC_BASE_URL": ANTHROPIC,
        }})
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "others cannot read it");
    }
    let path = PathBuf::from(&*file);
    drop(file);
    assert!(!path.exists());
}

#[test]
fn a_kept_subscription_goes_over_a_key_in_the_settings_and_is_checked() {
    let root = tempfile::tempdir().unwrap();
    write_settings(
        root.path(),
        "config/settings.json",
        &json!({ "env": { API_KEY_VARIABLE: "made-up-key" } }),
    );
    let mut options = options(root.path());
    let file = next(Some((SETUP_TOKEN, "made-up-token")))
        .apply(&mut options)
        .unwrap()
        .expect("a settings file");
    assert_eq!(options.billing_route, BillingRoute::SubscriptionToken);
    assert_eq!(options.environment.0[TOKEN_VARIABLE], "made-up-token");
    let settings: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        settings["env"][API_KEY_VARIABLE], "",
        "nothing is paid by use"
    );
    assert_eq!(settings["env"][TOKEN_VARIABLE], "made-up-token");
}

#[test]
fn a_whole_token_is_asked_for_a_subscription() {
    let methods = auth_methods();
    for method in &METHODS {
        let added = methods.iter().find(|added| added.method_id() == method.id);
        let Some(bcode_provider_auth_models::AuthMethodContribution::SecretFields {
            fields, ..
        }) = added
        else {
            panic!("{} can be added", method.id);
        };
        assert_eq!(fields[0].credential_id, method.credential_id);
        assert_eq!(fields[0].storage_key, method.variable);
    }
}

#[test]
fn a_broker_gives_a_command_and_no_key() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(Broker::read(root.path()), None);
    let written = json!({ "apiKeyHelper": "helper", "env": { BASE_URL: "http://broker.example" } });
    let at = format!("{BROKER_SETTINGS}/settings.json");
    write_settings(root.path(), &at, &written);
    // Claude Code's own subscription, as machines have it.
    write_settings(
        root.path(),
        "config/settings.json",
        &json!({ "env": { "CLAUDE_CODE_OAUTH_TOKEN": "made-up-token" } }),
    );
    let next = Next {
        generation: 2,
        given: Broker::read(root.path()).map(Given::Broker),
        note: None,
    };
    let mut options = options(root.path());
    let file = next.apply(&mut options).unwrap().expect("a settings file");
    assert_eq!(options.environment.0.len(), 1, "only HOME is left");
    let settings: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        settings,
        json!({ "apiKeyHelper": "helper", "env": {
            "ANTHROPIC_API_KEY": "",
            "ANTHROPIC_AUTH_TOKEN": "",
            "CLAUDE_CODE_OAUTH_TOKEN": "",
            "ANTHROPIC_BASE_URL": "http://broker.example",
        }})
    );
}

#[test]
fn claude_codes_own_sign_in_is_left_as_it_is() {
    let root = tempfile::tempdir().unwrap();
    let mut options = options(root.path());
    let before = options.environment.0.clone();
    assert!(next(None).apply(&mut options).unwrap().is_none());
    assert_eq!(options.environment.0, before);
    assert_eq!(options.settings_file, None);
}

#[test]
fn settings_tell_whether_the_own_sign_in_costs() {
    let root = tempfile::tempdir().unwrap();
    let costs = |settings: &Value| {
        write_settings(root.path(), "settings.json", settings);
        own_costs(root.path(), false)
    };
    assert!(!own_costs(&root.path().join("none"), false));
    assert!(!costs(
        &json!({ "env": { "CLAUDE_CODE_OAUTH_TOKEN": "t" } })
    ));
    assert!(!costs(
        &json!({ "apiKeyHelper": "", "env": { "ANTHROPIC_API_KEY": "" } })
    ));
    assert!(costs(&json!({ "apiKeyHelper": "helper" })));
    assert!(costs(&json!({ "env": { "ANTHROPIC_API_KEY": "k" } })));
    assert!(costs(&json!({ "env": { "CLAUDE_CODE_USE_BEDROCK": "1" } })));
}

/// As Claude Code 2.1.358 answered to a service that refused in these ways.
#[test]
fn only_a_sign_in_that_cannot_be_used_any_more_ends() {
    let message = |text: &str| json!({ "server_message": text });
    for (reply, expected) in [
        (
            json!({ "error": "billing_error", "api_error_type": "invalid_request_error" }),
            Some(HarnessSignInEnd::NoCredit),
        ),
        (
            json!({ "error": "unknown", "api_error_type": "billing_error" }),
            Some(HarnessSignInEnd::NoCredit),
        ),
        (
            json!({ "error": "unknown", "api_error_type": "invalid_request_error",
                "api_error_params": message("You have reached your specified API usage limits. \
                    You will regain access on 2027-02-01 at 00:00 UTC.") }),
            Some(HarnessSignInEnd::SpendingLimit),
        ),
        (
            json!({ "error": "rate_limit", "api_error_code": "enforced_spend_limit_reached" }),
            Some(HarnessSignInEnd::SpendingLimit),
        ),
        (
            json!({ "error": "authentication_failed", "api_error_status": 401 }),
            Some(HarnessSignInEnd::Refused),
        ),
        (
            json!({ "error": "invalid_request", "api_error": "org_disabled_credential" }),
            Some(HarnessSignInEnd::Refused),
        ),
        (
            json!({ "error": "rate_limit", "api_error_status": 429 }),
            None,
        ),
        (
            json!({ "error": "server_error", "api_error_status": 529 }),
            None,
        ),
        (
            json!({ "error": "invalid_request", "api_error_params": message("prompt is too long") }),
            None,
        ),
    ] {
        assert_eq!(end(&reply), expected, "{reply}");
    }
}
