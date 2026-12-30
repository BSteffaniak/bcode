//! Feature gates are checked as real consumers, without this package's dev-dependencies.

#[path = "support/cargo_consumer.rs"]
mod cargo_consumer;

use cargo_consumer::{IsolatedConsumer, compiler_errors};

#[test]
fn testing_surface_requires_opt_in_feature() {
    check_opt_in(
        "testing",
        "tests/ui/default_fail/testing_feature_is_opt_in.rs",
    );
}

#[test]
fn evaluation_surface_requires_opt_in_feature() {
    check_opt_in(
        "evaluation",
        "tests/ui/default_fail/evaluation_feature_is_opt_in.rs",
    );
}

fn check_opt_in(feature: &str, source: &str) {
    let consumer = IsolatedConsumer::new("bcode-feature-gate-consumer", "feature-gate-consumers");
    let bins = vec![("fixture".to_owned(), consumer.package_dir().join(source))];

    consumer.write_manifest(&[], &[], &bins);
    let disabled = consumer.check(&[]);
    assert!(
        !disabled.status.success(),
        "{feature} leaked into a default consumer"
    );
    let errors = compiler_errors(&disabled);
    assert!(
        !errors.is_empty()
            && errors.iter().all(|error| {
                error["code"]["code"] == "E0432"
                    && error["message"]
                        .as_str()
                        .is_some_and(|message| message.contains(&format!("`bcode::{feature}`")))
            }),
        "expected only the gated import failure, got:\n{}\n{}",
        String::from_utf8_lossy(&disabled.stdout),
        String::from_utf8_lossy(&disabled.stderr),
    );
    // The same API must compile when explicitly enabled. This also prevents an
    // unrelated dependency or fixture error from masquerading as a gate check.
    consumer.write_manifest(&[feature], &[], &bins);
    let enabled = consumer.check(&[]);
    assert!(
        enabled.status.success(),
        "explicit {feature} consumer failed:\n{}\n{}",
        String::from_utf8_lossy(&enabled.stdout),
        String::from_utf8_lossy(&enabled.stderr),
    );
}
