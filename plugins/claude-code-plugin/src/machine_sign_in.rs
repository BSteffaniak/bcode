//! How machines can use a Claude subscription: with a token made for them, or through the broker. The
//! sign-in of Claude Code on this computer is not copied, as it is renewed where it is used.
use crate::ClaudeCodePlugin;
use bcode_machine_models::agent::{
    self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackRequest, PackedSettings,
    PackedSignIn, SettingsRequest, SignInOffer, SignInState, SignInWay,
};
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
        ready(Ok(FoundSignIns {
            sign_ins: vec![found(account)],
        }))
    }

    fn pack(
        &self,
        _cx: &Call,
        _request: PackRequest,
    ) -> impl Future<Output = author::Result<PackedSignIn>> + Send {
        ready(Err(author::Error::service(
            "sign_in_failed",
            "whoever keeps the credentials of machines places this one",
        )))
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
