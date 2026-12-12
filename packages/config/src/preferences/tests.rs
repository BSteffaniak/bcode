use super::*;
use crate::{
    AuthProfileConfig, BcodeConfig, ConfigEnvironmentSnapshot, ConfigLoadOverrides,
    ModelProfileConfig,
};

fn choice(id: &str) -> StartupSelection {
    serde_json::from_value(
        serde_json::json!({"provider_plugin_id":"example.provider","model_id":id}),
    )
    .unwrap()
}

fn load_in(env: &ConfigEnvironmentSnapshot) -> BcodeConfig {
    crate::load_config_with_environment_and_overrides(env, &ConfigLoadOverrides::default()).unwrap()
}

#[test]
fn explicit_policy_never_cascades_to_legacy_or_mutates_config() {
    let root = tempfile::tempdir().unwrap();
    let env = ConfigEnvironmentSnapshot::isolated(root.path());
    startup::save_to(&startup::path_with_environment(&env), &choice("legacy")).unwrap();
    let path = path_with_environment(&env);
    assert_eq!(load_in(&env).startup_source, StartupSource::Legacy);
    assert!(!path.exists());
    store::update(&path, |p| {
        p.fixed = Some(choice("pin").into());
        p.remember(root.path(), choice("recent").into())?;
        p.presets.insert("review".into(), choice("preset"));
        assert!(p.toggle_favorite(choice("favorite")));
        Ok(())
    })
    .unwrap();
    let config = load_in(&env);
    assert_eq!(config.startup_source, StartupSource::Fixed);
    assert_eq!(config.model.model_id.as_deref(), Some("pin"));
    let wire = crate::encode_effective_config(&config).unwrap();
    let decoded = crate::decode_effective_config(&wire).unwrap();
    assert_eq!(decoded.startup_source, StartupSource::Unset);
    assert!(decoded.startup_snapshot.is_none());
    for (mode, expected, id) in [
        (StartupMode::Last, StartupSource::Last, Some("recent")),
        (StartupMode::Ask, StartupSource::Ask, None),
        (StartupMode::PerProject, StartupSource::Unset, None),
    ] {
        store::update(&path, |p| {
            p.mode = mode;
            Ok(())
        })
        .unwrap();
        let config = load_in(&env);
        assert_eq!(config.startup_source, expected);
        assert_eq!(config.model.model_id.as_deref(), id);
    }
    store::update(&path, |p| p.remember(root.path(), choice("project").into())).unwrap();
    let config = load_in(&env);
    assert_eq!(
        config.startup_source,
        StartupSource::Project(ProjectScope::Directory.key(root.path()).unwrap())
    );
    assert_eq!(config.model.model_id.as_deref(), Some("project"));
    std::fs::write(&path, "not JSON").unwrap();
    let config = load_in(&env);
    assert_eq!(config.startup_source, StartupSource::Unavailable);
    assert!(config.model.model_id.is_none());
    assert!(!root.path().join("config").exists());
}

#[test]
fn explicit_layers_and_environment_win_even_when_incomplete() {
    let root = tempfile::tempdir().unwrap();
    let mut env = ConfigEnvironmentSnapshot::isolated(root.path());
    store::update(&path_with_environment(&env), |p| {
        p.fixed = Some(choice("saved").into());
        Ok(())
    })
    .unwrap();
    let file = root.path().join("exclusive.toml");
    std::fs::write(&file, "").unwrap();
    let overrides = ConfigLoadOverrides {
        exclusive_config_path: Some(file),
        ..Default::default()
    };
    let explicit = crate::load_config_with_environment_and_overrides(&env, &overrides).unwrap();
    assert_eq!(explicit.startup_source, StartupSource::Configured);
    assert!(explicit.model.model_id.is_none());
    env.set_var("BCODE_AUTH_PROFILE", "missing");
    assert_eq!(load_in(&env).startup_source, StartupSource::Configured);
    assert!(load_in(&env).model.provider_plugin_id.is_none());
}

#[test]
fn authentication_recheck_detects_changed_source_even_for_same_model() {
    let root = tempfile::tempdir().unwrap();
    let env = ConfigEnvironmentSnapshot::isolated(root.path());
    let path = path_with_environment(&env);
    let mut selected = choice("m");
    selected.environment_variable = Some("FIRST_KEY".into());
    selected.environment_auth_provider = Some("example.auth".into());
    selected.environment_method = Some("api_key".into());
    selected.environment_credential = Some("key".into());
    store::update(&path, |p| {
        p.fixed = Some(selected.clone().into());
        Ok(())
    })
    .unwrap();
    let config = load_in(&env);
    assert_eq!(
        resolution::recheck(&config, &env).unwrap(),
        Some(selected.clone())
    );
    selected.environment_variable = Some("SECOND_KEY".into());
    store::update(&path, |p| {
        p.fixed = Some(selected.into());
        Ok(())
    })
    .unwrap();
    assert!(resolution::recheck(&config, &env).is_err());
}

#[test]
fn partial_requests_require_one_unambiguous_profile_and_account() {
    let root = tempfile::tempdir().unwrap();
    let env = ConfigEnvironmentSnapshot::isolated(root.path());
    let mut config = BcodeConfig::default();
    let profile = ModelProfileConfig {
        provider_plugin_id: "example.provider".into(),
        model_id: Some("m".into()),
        auth_profile: Some("a".into()),
        ..Default::default()
    };
    config
        .model
        .profiles
        .insert("first".into(), profile.clone());
    config.auth.profiles.insert(
        "a".into(),
        AuthProfileConfig {
            backend: "env".into(),
            ..Default::default()
        },
    );
    for (model_id, auth_profile) in [(Some("m".to_owned()), None), (None, Some("a".to_owned()))] {
        store::update(&path_with_environment(&env), |p| {
            p.fixed = Some(Preference::Partial {
                provider_plugin_id: "example.provider".into(),
                model_id,
                auth_profile,
                model_profile: None,
                context: None,
            });
            Ok(())
        })
        .unwrap();
        let resolve = |mut value: BcodeConfig| {
            let _ = apply(&mut value, &ConfigLoadOverrides::default(), &env);
            value
        };
        let resolved = resolve(config.clone());
        assert_eq!(resolved.model.profile.as_deref(), Some("first"));
        assert_eq!(resolved.startup_source, StartupSource::Fixed);
        assert!(!resolved.startup_selection_applied);
        let mut ambiguous = config.clone();
        ambiguous
            .model
            .profiles
            .insert("second".into(), profile.clone());
        let mut missing = config.clone();
        missing.auth.profiles.clear();
        for invalid in [ambiguous, missing] {
            let invalid = resolve(invalid);
            assert_eq!(invalid.startup_source, StartupSource::Unavailable);
            assert!(invalid.model.profile.is_none());
            assert!(invalid.model.model_id.is_none());
        }
    }
}
