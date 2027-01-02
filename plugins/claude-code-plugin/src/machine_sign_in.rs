//! How machines can use a Claude subscription: with a token made for them, or through the broker. The
//! sign-in of Claude Code on this computer is not copied, as it is renewed where it is used.
//!
//! A machine with a subscription can have the API credit of the broker beside it, for when the
//! subscription is at its limit.
use crate::{
    ClaudeCodePlugin,
    host_sign_ins::{BROKER_SETTINGS, SETUP_TOKEN},
};
use bcode_machine_models::CLAUDE_CREDIT;
use bcode_machine_models::agent::{
    self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackRequest, PackedSettings,
    PackedSignIn, SettingsRequest, SignInOffer, SignInState, SignInWay,
};
use bcode_provider_auth::machine_sign_ins::ProviderSignIns;
use bmux_plugin_sdk::author::{self, Call};
use serde_json::Value;
use std::{
    future::{Future, ready},
    path::{Path, PathBuf},
};

/// Whose account Claude Code uses here, from its own note of it.
fn account(home: &Path) -> Option<String> {
    let own = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    let note = own
        .unwrap_or_else(|| home.to_path_buf())
        .join(".claude.json");
    account_in(&std::fs::read_to_string(note).ok()?)
}

fn account_in(note: &str) -> Option<String> {
    let note: Value = serde_json::from_str(note).ok()?;
    let address = note["oauthAccount"]["emailAddress"].as_str()?;
    Some(address.to_owned())
}

fn found(account: Option<String>) -> FoundSignIn {
    let offer = |way, credential: Option<&str>| SignInOffer {
        way,
        risk: None,
        exclusive: false,
        missing: None,
        fix: None,
        credential: credential.map(str::to_owned),
    };
    FoundSignIn {
        name: "claude".to_owned(),
        title: "Claude sign-in of Claude Code".to_owned(),
        harnesses: vec!["claude-code".to_owned()],
        state: if account.is_some() {
            SignInState::SignedIn
        } else {
            SignInState::SignedOut
        },
        reason: None,
        account,
        ends_at: None,
        fingerprint: None,
        sign_in: Some("claude auth login".to_owned()),
        sign_in_there: None,
        ways: vec![
            offer(SignInWay::Relay, None),
            offer(SignInWay::Token, Some("claude")),
        ],
    }
}

/// The subscriptions that Bcode keeps here beside Claude Code's own. They were made to be used
/// elsewhere, so that machines can have copies. API keys are not offered: those stay with the broker.
fn kept() -> Result<Vec<FoundSignIn>, String> {
    let sign_ins = with_kept(|sign_ins| sign_ins.find())?.sign_ins;
    let is_kept = |found: &FoundSignIn| found.state != SignInState::SignedOut;
    Ok(sign_ins.into_iter().filter(is_kept).map(titled).collect())
}

fn titled(mut found: FoundSignIn) -> FoundSignIn {
    "Claude subscription in Bcode".clone_into(&mut found.title);
    found.harnesses = vec!["claude-code".to_owned()];
    for offer in &mut found.ways {
        offer.risk = Some(
            "Whoever gets the token can use your subscription until you end it on claude.ai"
                .to_owned(),
        );
    }
    found
}

fn with_kept<T>(act: impl FnOnce(ProviderSignIns<'_>) -> T) -> T {
    let mut provider = crate::auth_contribution();
    (provider.methods).retain(|method| method.method_id() == SETUP_TOKEN);
    act(ProviderSignIns {
        plugin_id: crate::PLUGIN_ID,
        providers: &[provider],
    })
}

/// The API credit that a machine gets beside a subscription. Only the broker has the key of it, so
/// that there is nobody to sign in here.
fn credit() -> FoundSignIn {
    let mut credit = found(None);
    CLAUDE_CREDIT.clone_into(&mut credit.name);
    "Anthropic API credit, for when Claude is at its limit".clone_into(&mut credit.title);
    credit.sign_in = None;
    credit.ways.retain(|offer| offer.way == SignInWay::Relay);
    credit
}

/// Bcode there finds the settings in a directory of their own, and Claude Code's stay as they are.
fn relayed(credential: &str) -> author::Result<PackedSignIn> {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    if credential.is_empty() || !credential.bytes().all(plain) {
        return Err(failed("the broker's credential has an unexpected name"));
    }
    let directory = format!("d=\"${{XDG_CONFIG_HOME:-$HOME/.config}}/bcode/{BROKER_SETTINGS}\"\n");
    Ok(PackedSignIn {
        place: format!(
            "{directory}bcode auth-broker connect --device \"$BROKER_DEVICE\" \
             --claude '{credential}' --claude-home \"$d\"\n"
        ),
        remove: format!("{directory}rm -f \"$d/settings.json\"\n"),
        check: Some(
            "bcode auth-broker token --device \"$BROKER_DEVICE\" >/dev/null 2>&1\n".to_owned(),
        ),
        renew_by: None,
    })
}

fn failed(error: &str) -> author::Error {
    author::Error::service("sign_in_failed", error)
}

impl agent::v1::AgentSignIn for ClaudeCodePlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<AgentDescription>> + Send {
        ready(Ok(AgentDescription {
            programs: vec![AgentProgram {
                harness: "claude-code".to_owned(),
                title: "Claude Code".to_owned(),
                there: "command -v claude".to_owned(),
                // https://code.claude.com/docs/en/setup
                install: Some(
                    "set -e\nscript=$(curl -fsSL https://claude.ai/install.sh)\n\
                     printf '%s\\n' \"$script\" | bash"
                        .to_owned(),
                ),
                by_hand: Some(
                    "https://code.claude.com/docs/en/setup says how to install it".to_owned(),
                ),
            }],
        }))
    }

    fn find(&self, _cx: &Call) -> impl Future<Output = author::Result<FoundSignIns>> + Send {
        let account = std::env::home_dir().and_then(|home| account(&home));
        let sign_ins = kept().map(|mut sign_ins| {
            sign_ins.extend([found(account), credit()]);
            FoundSignIns { sign_ins }
        });
        ready(sign_ins.map_err(|error| failed(&error)))
    }

    fn pack(
        &self,
        _cx: &Call,
        request: PackRequest,
    ) -> impl Future<Output = author::Result<PackedSignIn>> + Send {
        ready(match (request.name.as_str(), &request.broker) {
            (CLAUDE_CREDIT, Some(broker)) => relayed(&broker.credential),
            (_, None) => {
                with_kept(|sign_ins| sign_ins.pack(&request)).map_err(|error| failed(&error))
            }
            _ => Err(failed(
                "whoever keeps the credentials of machines places this one",
            )),
        })
    }

    fn settings(
        &self,
        _cx: &Call,
        _request: SettingsRequest,
    ) -> impl Future<Output = author::Result<PackedSettings>> + Send {
        // Its settings file also has the sign-in there, and Bcode chooses the model.
        ready(Ok(PackedSettings { packed: None }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn credit_gets_settings_of_its_own_and_goes_without_a_trace() {
        let root = tempfile::tempdir().expect("root");
        let programs = root.path().join("bin");
        std::fs::create_dir(&programs).expect("bin");
        let fake = "#!/bin/sh\necho \"$@\" >\"$HOME/said\"\nfor d; do :; done\nmkdir -p \"$d\"\n\
                    echo '{\"apiKeyHelper\":\"h\",\"env\":{\"ANTHROPIC_BASE_URL\":\"u\"}}' >\"$d/settings.json\"\n";
        let program = programs.join("bcode");
        std::fs::write(&program, fake).expect("fake");
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&program, mode).expect("mode");
        let run = |script: &str| {
            let status = std::process::Command::new("sh")
                .args(["-c", script])
                .env_clear()
                .env("HOME", root.path())
                .env("BROKER_DEVICE", "/device")
                .env("PATH", format!("{}:/usr/bin:/bin", programs.display()))
                .status();
            assert!(status.expect("sh").success());
        };
        let packed = relayed("work").expect("packed");
        run(&packed.place);
        let config = root.path().join(".config/bcode");
        assert!(crate::host_sign_ins::has_broker(&config));
        let said = std::fs::read_to_string(root.path().join("said")).expect("said");
        assert!(said.contains("--device /device --claude work"), "{said}");
        run(&packed.remove);
        assert!(!crate::host_sign_ins::has_broker(&config));
        assert!(relayed("it's").is_err());
    }

    #[test]
    fn machines_are_offered_subscriptions_and_never_a_key() {
        with_kept(|sign_ins| {
            let [provider] = sign_ins.providers else {
                panic!("one provider");
            };
            let methods = (provider.methods.iter())
                .map(bcode_provider_auth_models::AuthMethodContribution::method_id);
            assert_eq!(methods.collect::<Vec<_>>(), [SETUP_TOKEN]);
        });
    }

    #[test]
    fn only_the_address_of_the_account_is_read() {
        let note = r#"{"oauthAccount":{"emailAddress":"me@example.com","x":"secret"}}"#;
        let one = found(account_in(note));
        assert_eq!(one.account.as_deref(), Some("me@example.com"));
        assert_eq!(one.state, SignInState::SignedIn);
        assert!(one.ways.iter().all(|offer| offer.way != SignInWay::Copy));
        assert_eq!(found(account_in("{}")).state, SignInState::SignedOut);
    }
}
