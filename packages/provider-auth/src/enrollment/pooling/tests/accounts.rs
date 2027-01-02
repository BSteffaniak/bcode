use super::*;
use crate::enrollment::{EnrollmentIntent, plan_intent};
use bcode_config::RuntimeAuthTransaction;

fn account(
    config: &BcodeConfig,
    runtime: &RuntimeAuthSubscriptions,
    name: Option<&str>,
    intent: EnrollmentIntent,
) -> Result<EnrollmentPlan, EnrollmentError> {
    plan_intent(
        config,
        runtime,
        &provider(),
        ("example.plugin", "browser"),
        EnrollmentDestination {
            profile: name.map(str::to_owned),
            ..Default::default()
        },
        intent,
        Some(&capability()),
    )
}

#[test]
fn multiple_named_accounts_never_create_defaults_or_replace_routing() {
    let dir = tempfile::tempdir().unwrap();
    let mut tx = RuntimeAuthTransaction::acquire_at(dir.path().join("registry.toml")).unwrap();
    let config = BcodeConfig::default();
    let mut expected = tx.snapshot().unwrap();
    for name in ["one", "two"] {
        let plan = account(&config, &expected, Some(name), EnrollmentIntent::AddNamed).unwrap();
        plan.validate_account(&config, &expected).unwrap();
        let outcome = complete_with_config(&plan, &config).unwrap();
        assert!(!outcome.automatic && !outcome.joined && outcome.pool.is_none());
        assert_eq!(plan.publication, Publication::ProfileOnly);
        plan.complete_named(&config, &mut tx).unwrap();
        expected.profiles.insert(name.into(), plan.metadata.clone());
        expected.added.push(name.into());
        let mut renewal =
            account(&config, &expected, Some(name), EnrollmentIntent::Reconnect).unwrap();
        renewal.complete_named(&config, &mut tx).unwrap();
        renewal.prepared.publish_runtime = true;
        assert!(renewal.complete_named(&config, &mut tx).is_err());
        assert_eq!(tx.snapshot().unwrap(), expected);
        assert!(plan.validate_account(&config, &expected).is_err());
        assert!(plan.complete_named(&config, &mut tx).is_err());
        assert!(account(&config, &expected, Some(name), EnrollmentIntent::AddNamed).is_err());
    }
    assert!(expected.bindings.is_empty() && expected.pools.is_empty());
    let mut routed = expected.clone();
    routed.bindings.insert(
        "example".into(),
        RuntimeAuthBinding {
            profile: "one".into(),
            owner_plugin_id: "example.plugin".into(),
        },
    );
    routed
        .pools
        .insert("manual".into(), RuntimeAuthSubscriptionPool::default());
    tx.commit(&expected, &routed).unwrap();
    let third = account(&config, &routed, Some("three"), EnrollmentIntent::AddNamed).unwrap();
    third.complete_named(&config, &mut tx).unwrap();
    routed.profiles.insert("three".into(), third.metadata);
    assert_eq!(tx.snapshot().unwrap(), routed);
}

#[test]
fn reject_dangling_routes_aliases_and_implicit_names_before_custody() {
    let mut config = BcodeConfig::default();
    let mut runtime = RuntimeAuthSubscriptions::default();
    for name in [
        None,
        Some(""),
        Some(" foo"),
        Some("example"),
        Some("ctx-1-a-one"),
        Some("../one"),
    ] {
        assert!(account(&config, &runtime, name, EnrollmentIntent::AddNamed).is_err());
    }
    let plan = account(&config, &runtime, Some("one"), EnrollmentIntent::AddNamed).unwrap();
    config.model.auth_profile = Some("one".into());
    assert!(complete_with_config(&plan, &config).is_err());
    assert!(account(&config, &runtime, Some("one"), EnrollmentIntent::AddNamed).is_err());
    config.model.auth_profile = None;
    runtime.profiles.insert("different".into(), plan.metadata);
    assert!(account(&config, &runtime, Some("one"), EnrollmentIntent::AddNamed).is_err());
    runtime.profiles.clear();
    config.auth.pools.insert(
        "manual".into(),
        AuthPoolConfig {
            profiles: vec!["one".into()],
            ..Default::default()
        },
    );
    assert!(account(&config, &runtime, Some("one"), EnrollmentIntent::AddNamed).is_err());
}

#[test]
fn reconnect_requires_exact_existing_account_and_unchanged_policy() {
    let config = BcodeConfig::default();
    let first = make_plan(
        &config,
        &RuntimeAuthSubscriptions::default(),
        "one",
        PoolEnrollment::Automatic,
    )
    .unwrap();
    let mut runtime = apply(&first);
    let second = account(&config, &runtime, Some("two"), EnrollmentIntent::AddNamed).unwrap();
    runtime.profiles.insert("two".into(), second.metadata);
    for name in [None, Some(""), Some("missing")] {
        assert!(account(&config, &runtime, name, EnrollmentIntent::Reconnect).is_err());
    }
    let mut reconnect =
        account(&config, &runtime, Some("two"), EnrollmentIntent::Reconnect).unwrap();
    reconnect.validate_account(&config, &runtime).unwrap();
    assert_eq!(reconnect.publication, Publication::Reconnect);
    assert_eq!(reconnect.prepared.resolved.profile_name, "two");
    assert!(!reconnect.prepared.publish_runtime);
    assert!(reconnect.pool.is_none());
    assert_eq!(
        complete_with_config(&reconnect, &config).unwrap().profile,
        "two"
    );
    reconnect
        .prepared
        .resolved
        .profile
        .settings
        .insert("device_seal".into(), "disabled".into());
    assert!(complete_with_config(&reconnect, &config).is_err());
    runtime.profiles.get_mut("two").unwrap().scheme = "device".into();
    assert!(account(&config, &runtime, Some("two"), EnrollmentIntent::Reconnect).is_err());
    runtime.pools.values_mut().next().unwrap().profiles[0].storage_profile = "different".into();
    assert!(account(&config, &runtime, Some("one"), EnrollmentIntent::Reconnect).is_err());
}
