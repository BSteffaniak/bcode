use super::super::{RefreshOperation, native};
use super::*;
use crate::lifecycle::AuthVaultLifecycle;
use bcode_plugin_sdk::{ServiceOutcome, decode_endpoint_response_payload};
use bcode_provider_auth_models::host_contract::client::BeginRefreshEndpoint;
use bcode_provider_auth_models::{
    AuthMethodContribution, AuthRefreshAttemptRequest, AuthRefreshBeginRequest,
    AuthRefreshCommitRequest, AuthSecretField, AuthSecretValidation,
};
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};

const CHILD_VAULT: &str = "BCODE_TEST_REFRESH_CHILD_VAULT";

/// One account of the vault at `path`.
struct Account {
    path: PathBuf,
    profile: ResolvedAuthProfile,
    method: AuthMethodContribution,
}

fn tokens(name: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("access_token".into(), format!("{name}-access")),
        ("refresh_token".into(), format!("{name}-refresh")),
    ])
}

fn record(name: &str) -> BTreeMap<String, Option<String>> {
    tokens(name)
        .into_iter()
        .map(|(id, value)| (id, Some(value)))
        .collect()
}

impl Account {
    fn new(path: &Path, name: &str) -> Self {
        let field = |id: &str| AuthSecretField {
            invocation_env: Vec::new(),
            discovery_sources: Vec::new(),
            credential_id: id.to_owned(),
            storage_key: id.to_ascii_uppercase(),
            prompt: id.to_owned(),
            optional: false,
            validation: AuthSecretValidation::default(),
        };
        Self {
            path: path.to_owned(),
            profile: ResolvedAuthProfile {
                profile_name: name.to_owned(),
                provider_id: "example".to_owned(),
                owner_plugin_id: "example.provider".to_owned(),
                profile: bcode_config::AuthProfileConfig {
                    backend: "sshenv".to_owned(),
                    provider_id: Some("example".to_owned()),
                    owner_plugin_id: Some("example.provider".to_owned()),
                    scheme: Some("tokens".to_owned()),
                    map: BTreeMap::new(),
                    settings: BTreeMap::from([
                        ("vault".to_owned(), path.display().to_string()),
                        ("device_seal".to_owned(), "off".to_owned()),
                    ]),
                },
                source: AuthProfileSource::Declarative,
            },
            method: AuthMethodContribution::SecretFields {
                method_id: "tokens".to_owned(),
                display_name: "Tokens".to_owned(),
                fields: vec![field("access_token"), field("refresh_token")],
                supports_verification: false,
                supports_revocation: false,
            },
        }
    }

    fn signed_in(path: &Path, name: &str) -> Self {
        let account = Self::new(path, name);
        account.sign_in("old").unwrap();
        account
    }

    fn lifecycle(&self) -> AuthVaultLifecycle<'_> {
        AuthVaultLifecycle::new(&self.profile, "example", "example.provider", &self.method).unwrap()
    }

    fn sign_in(&self, name: &str) -> Result<(), AuthVaultLifecycleError> {
        self.lifecycle().replace_owned(tokens(name)).map(|_| ())
    }

    fn read(&self) -> Result<BTreeMap<String, String>, AuthVaultLifecycleError> {
        self.lifecycle().read()
    }

    fn begin(&self, name: &str, staged: Option<bool>) -> Result<String, AuthVaultLifecycleError> {
        native::resolve(
            &self.profile,
            &self.method,
            RefreshOperation::Begin(AuthRefreshBeginRequest {
                schema_version: 1,
                provider_id: "example".into(),
                profile: self.profile.profile_name.clone(),
                credentials: record(name),
                staged,
            }),
        )
        .map(|answer| {
            let ServiceOutcome::Responded { response } = answer else {
                panic!("{answer:?}")
            };
            decode_endpoint_response_payload::<BeginRefreshEndpoint>(&response)
                .unwrap()
                .attempt
        })
    }

    fn attempt(&self, attempt: &str) -> AuthRefreshAttemptRequest {
        AuthRefreshAttemptRequest {
            schema_version: 1,
            provider_id: "example".into(),
            profile: self.profile.profile_name.clone(),
            attempt: attempt.to_owned(),
        }
    }

    fn dispatch(&self, attempt: &str) -> Result<(), AuthVaultLifecycleError> {
        let operation = RefreshOperation::Dispatch(self.attempt(attempt));
        native::resolve(&self.profile, &self.method, operation).map(|_| ())
    }

    fn abandon(&self, attempt: &str) -> Result<(), AuthVaultLifecycleError> {
        let operation = RefreshOperation::Abandon(self.attempt(attempt));
        native::resolve(&self.profile, &self.method, operation).map(|_| ())
    }

    fn commit(&self, attempt: &str, name: &str) -> Result<(), AuthVaultLifecycleError> {
        native::resolve(
            &self.profile,
            &self.method,
            RefreshOperation::Commit(AuthRefreshCommitRequest {
                schema_version: 1,
                provider_id: "example".into(),
                profile: self.profile.profile_name.clone(),
                attempt: attempt.to_owned(),
                credentials: record(name),
            }),
        )
        .map(|_| ())
    }

    fn coordination(&self, file: &str) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".refresh");
        PathBuf::from(name).join(file)
    }

    /// The fence an older build left for this account, resolved from `source`.
    fn lock_as_older_build(&self, source: AuthProfileSource) -> String {
        let mut resolved = self.profile.clone();
        resolved.source = source;
        let attempt = "a".repeat(64);
        let fence = serde_json::json!({
            "version": 1,
            "attempt": attempt,
            "profile_binding": crate::operations::provisioning_binding(&resolved).unwrap(),
        });
        std::fs::write(self.coordination(REFRESH), fence.to_string()).unwrap();
        attempt
    }
}

/// Make the admission of the fence in `record` older than its lease.
fn expire(record: &Path) {
    let mut fence: serde_json::Value =
        serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    fence["admitted_unix"] = (now_unix() - ADMISSION_LEASE.as_secs()).into();
    std::fs::write(record, fence.to_string()).unwrap();
}

fn blocked<T: std::fmt::Debug>(result: &Result<T, AuthVaultLifecycleError>) {
    assert!(
        matches!(result, Err(AuthVaultLifecycleError::RefreshBlocked)),
        "{result:?}"
    );
}

fn stale<T: std::fmt::Debug>(result: &Result<T, AuthVaultLifecycleError>) {
    assert!(
        matches!(result, Err(AuthVaultLifecycleError::RefreshStale)),
        "{result:?}"
    );
}

#[test]
fn an_abandoned_attempt_lets_the_next_request_refresh_again() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::signed_in(&root.path().join("vault"), "one");
    // Refused after it was sent, as by 429, and never sent.
    for sent in [true, false] {
        let attempt = account.begin("old", Some(true)).unwrap();
        if sent {
            account.dispatch(&attempt).unwrap();
        }
        blocked(&account.read());
        stale(&account.abandon(&"f".repeat(64)));
        account.abandon(&attempt).unwrap();
        assert_eq!(account.read().unwrap(), tokens("old"));
        stale(&account.dispatch(&attempt));
        stale(&account.commit(&attempt, "late"));
    }
    let attempt = account.begin("old", Some(true)).unwrap();
    account.dispatch(&attempt).unwrap();
    account.commit(&attempt, "rotated").unwrap();
    assert_eq!(account.read().unwrap(), tokens("rotated"));
}

#[test]
fn an_admission_that_was_never_dispatched_ends_by_itself() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::signed_in(&root.path().join("vault"), "one");
    let abandoned = account.begin("old", Some(true)).unwrap();
    blocked(&account.begin("old", Some(true)));
    expire(&account.coordination(REFRESH));
    assert_eq!(account.read().unwrap(), tokens("old"));
    let next = account.begin("old", Some(true)).unwrap();
    // The first attempt must not send the credential that the second one now owns.
    stale(&account.dispatch(&abandoned));
    account.dispatch(&next).unwrap();
    expire(&account.coordination(REFRESH));
    blocked(&account.read());
    blocked(&account.begin("old", Some(true)));
}

#[test]
fn an_expired_admission_cannot_be_dispatched_after_the_credentials_changed() {
    let changes: [fn(&AuthVaultLifecycle<'_>); 4] = [
        |lifecycle| lifecycle.delete().unwrap(),
        |lifecycle| drop(lifecycle.update(record("newer")).unwrap()),
        |lifecycle| drop(lifecycle.upsert(tokens("newer")).unwrap()),
        |lifecycle| drop(lifecycle.replace_owned(tokens("newer")).unwrap()),
    ];
    for change in changes {
        let root = tempfile::tempdir().unwrap();
        let account = Account::signed_in(&root.path().join("vault"), "one");
        // The provider was still connecting, or the computer slept, for longer than the lease.
        let late = account.begin("old", Some(true)).unwrap();
        expire(&account.coordination(REFRESH));
        change(&account.lifecycle());
        let after = account.read().ok();
        stale(&account.dispatch(&late));
        stale(&account.commit(&late, "late"));
        assert_eq!(account.read().ok(), after);
    }
}

#[test]
fn an_upsert_of_every_required_field_signs_in_and_keeps_omitted_optional_values() {
    let root = tempfile::tempdir().unwrap();
    let mut account = Account::new(&root.path().join("vault"), "one");
    let AuthMethodContribution::SecretFields { fields, .. } = &mut account.method else {
        unreachable!("the example account uses secret fields");
    };
    let mut label = fields[0].clone();
    label.credential_id = "label".to_owned();
    label.storage_key = "LABEL".to_owned();
    label.optional = true;
    fields.push(label);
    let labelled = |name: &str| {
        let mut values = tokens(name);
        values.insert("label".to_owned(), "kept".to_owned());
        values
    };
    account.lifecycle().replace_owned(labelled("old")).unwrap();
    std::fs::write(account.coordination(REFRESH), b"{\"version\":").unwrap();
    blocked(&account.read());
    account.lifecycle().upsert(tokens("new")).unwrap();
    assert_eq!(account.read().unwrap(), labelled("new"));
    assert!(!account.coordination(REFRESH).exists());
}

#[test]
fn a_provider_without_staged_admission_is_ambiguous_at_once() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::signed_in(&root.path().join("vault"), "one");
    account.begin("old", None).unwrap();
    expire(&account.coordination(REFRESH));
    blocked(&account.read());
}

#[test]
fn an_ambiguous_refresh_ends_with_a_complete_sign_in_only() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::signed_in(&root.path().join("vault"), "one");
    let attempt = account.begin("old", Some(true)).unwrap();
    account.dispatch(&attempt).unwrap();
    let lifecycle = account.lifecycle();
    blocked(&account.read());
    blocked(&lifecycle.inspect());
    blocked(&lifecycle.update(record("update")));
    let mut incomplete = tokens("incomplete");
    incomplete.remove("refresh_token");
    blocked(&lifecycle.upsert(incomplete.clone()));
    blocked(&lifecycle.delete());
    blocked(&lifecycle.replace_owned(BTreeMap::new()));
    blocked(&lifecycle.replace_owned(incomplete));

    account.sign_in("new").unwrap();
    assert_eq!(account.read().unwrap(), tokens("new"));
    stale(&account.commit(&attempt, "late"));
    stale(&account.abandon(&attempt));
    assert_eq!(account.read().unwrap(), tokens("new"));
    let attempt = account.begin("new", Some(true)).unwrap();
    account.dispatch(&attempt).unwrap();
    account.commit(&attempt, "rotated").unwrap();
    assert_eq!(account.read().unwrap(), tokens("rotated"));
}

#[test]
fn fences_of_two_profiles_are_independent() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("vault");
    let (one, two) = (
        Account::signed_in(&path, "one"),
        Account::signed_in(&path, "two"),
    );
    let first = one.begin("old", Some(true)).unwrap();
    one.dispatch(&first).unwrap();
    assert_eq!(two.read().unwrap(), tokens("old"));
    let second = two.begin("old", Some(true)).unwrap();
    two.dispatch(&second).unwrap();
    blocked(&two.read());
    // Signing in to one account neither ends nor blocks the other's refresh.
    stale(&one.commit(&second, "crossed"));
    one.sign_in("new").unwrap();
    blocked(&two.read());
    two.commit(&second, "rotated").unwrap();
    assert_eq!(one.read().unwrap(), tokens("new"));
    assert_eq!(two.read().unwrap(), tokens("rotated"));
    stale(&one.commit(&first, "late"));
}

#[test]
fn a_vault_locked_by_an_older_build_recovers_through_sign_in() {
    for source in [AuthProfileSource::Declarative, AuthProfileSource::Runtime] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("vault");
        let (one, two) = (
            Account::signed_in(&path, "one"),
            Account::signed_in(&path, "two"),
        );
        let old = one.lock_as_older_build(source);
        blocked(&one.read());
        blocked(&one.begin("old", Some(true)));
        // The other account keeps working, including its refresh.
        assert_eq!(two.read().unwrap(), tokens("old"));
        let attempt = two.begin("old", Some(true)).unwrap();
        two.dispatch(&attempt).unwrap();
        two.commit(&attempt, "rotated").unwrap();
        two.sign_in("new").unwrap();
        blocked(&one.read());

        one.sign_in("new").unwrap();
        assert_eq!(one.read().unwrap(), tokens("new"));
        assert!(!one.coordination(REFRESH).exists());
        stale(&one.commit(&old, "late"));
    }
}

#[test]
fn sign_in_with_another_device_seal_setting_ends_an_older_fence() {
    let root = tempfile::tempdir().unwrap();
    let mut account = Account::signed_in(&root.path().join("vault"), "one");
    account.profile.profile.settings.remove("device_seal");
    account.lock_as_older_build(AuthProfileSource::Declarative);
    // `bcode auth login --no-device-seal` changes the setting for the sign-in alone.
    let mut sign_in = Account::new(&account.path, "one");
    let settings = &mut sign_in.profile.profile.settings;
    settings.insert("device_seal".to_owned(), "disabled".to_owned());
    sign_in.sign_in("new").unwrap();
    assert!(!account.coordination(REFRESH).exists());
}

#[test]
fn unreadable_fences_block_until_sign_in_and_newer_fences_are_kept() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::signed_in(&root.path().join("vault"), "one");
    std::fs::write(account.coordination(REFRESH), b"{\"version\":").unwrap();
    blocked(&account.read());
    account.sign_in("new").unwrap();
    assert_eq!(account.read().unwrap(), tokens("new"));

    let newer = br#"{"version":3}"#;
    std::fs::write(account.coordination(REFRESH), newer).unwrap();
    blocked(&account.read());
    blocked(&account.sign_in("newest"));
    assert_eq!(std::fs::read(account.coordination(REFRESH)).unwrap(), newer);
    std::fs::remove_file(account.coordination(REFRESH)).unwrap();
    assert_eq!(
        account.read().unwrap(),
        tokens("new"),
        "nothing was changed"
    );
}

#[test]
fn interrupted_coordinator_creation_does_not_lock_the_vault() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::signed_in(&root.path().join("vault"), "one");
    std::fs::remove_file(account.coordination("owner.lock")).unwrap();
    account.sign_in("new").unwrap();
    assert_eq!(account.read().unwrap(), tokens("new"));
}

#[test]
fn commit_and_upsert_wait_for_another_credential_operation() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::signed_in(&root.path().join("vault"), "one");
    let attempt = account.begin("old", Some(true)).unwrap();
    for commit in [true, false] {
        let held = native::sign_in_guard(&account.path).unwrap();
        let (written, outcome) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let account = &account;
            let attempt = &attempt;
            let change = scope.spawn(move || {
                let result = if commit {
                    account.commit(attempt, "rotated")
                } else {
                    account.lifecycle().upsert(tokens("upsert")).map(|_| ())
                };
                written.send(()).unwrap();
                result
            });
            // Nothing is written while another operation holds the vault.
            assert!(outcome.recv_timeout(Duration::from_millis(200)).is_err());
            drop(held);
            change.join().unwrap().unwrap();
        });
    }
    assert_eq!(account.read().unwrap(), tokens("upsert"));
}

/// Not a test of its own: the other process of the tests below, which start this executable
/// with [`CHILD_VAULT`]. It sends a refresh and then follows its parent's orders.
#[test]
fn refreshing_child_process() {
    let Some(path) = std::env::var_os(CHILD_VAULT) else {
        return;
    };
    let account = Account::new(Path::new(&path), "one");
    let attempt = account.begin("old", Some(true)).unwrap();
    account.dispatch(&attempt).unwrap();
    println!("\nchild: dispatched");
    for order in std::io::stdin().lock().lines() {
        match order.unwrap().as_str() {
            "commit" => {
                let result = account.commit(&attempt, "late");
                println!("\nchild: committed {}", result.is_ok());
            }
            _ => std::process::abort(),
        }
    }
}

struct Child {
    process: std::process::Child,
    lines: std::io::Lines<BufReader<std::process::ChildStdout>>,
}

impl Child {
    fn start(path: &Path) -> Self {
        let mut process = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "operations::refresh::fence::tests::refreshing_child_process",
                "--nocapture",
            ])
            .env(CHILD_VAULT, path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(process.stdout.take().unwrap()).lines();
        let mut child = Self { process, lines };
        assert_eq!(child.answer(), "child: dispatched");
        child
    }

    fn order(&mut self, order: &str) {
        writeln!(self.process.stdin.as_mut().unwrap(), "{order}").unwrap();
    }

    fn answer(&mut self) -> String {
        self.lines
            .by_ref()
            .map(Result::unwrap)
            .find(|line| line.starts_with("child: "))
            .expect("the child answers")
    }
}

#[test]
fn another_process_cannot_commit_an_old_attempt_over_a_new_sign_in() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::signed_in(&root.path().join("vault"), "one");
    let mut child = Child::start(&account.path);
    blocked(&account.read());
    account.sign_in("new").unwrap();
    child.order("commit");
    assert_eq!(child.answer(), "child: committed false");
    assert_eq!(account.read().unwrap(), tokens("new"));
    child.order("exit");
    child.process.wait().unwrap();
}

#[test]
fn a_crash_between_exchange_and_commit_is_ambiguous_until_sign_in() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::signed_in(&root.path().join("vault"), "one");
    let mut child = Child::start(&account.path);
    child.order("crash");
    assert!(!child.process.wait().unwrap().success());
    blocked(&account.read());
    blocked(&account.begin("old", Some(true)));
    account.sign_in("new").unwrap();
    assert_eq!(account.read().unwrap(), tokens("new"));
    account.begin("new", Some(true)).unwrap();
}
