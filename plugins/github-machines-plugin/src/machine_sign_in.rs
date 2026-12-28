//! How machines can use a sign-in to GitHub: the user's own of `gh`, one made for machines, or the
//! broker's.
use bcode_machine_models::agent::{FoundSignIn, FoundSignIns, SignInOffer, SignInState, SignInWay};
use std::{
    path::Path,
    process::{Command, Stdio},
};

const HOST: &str = "github.com";

/// Whether `gh` has a token here. It is neither read nor checked at GitHub.
fn is_signed_in(gh: &Path) -> Option<bool> {
    let status = Command::new(gh)
        .args(["auth", "token", "--hostname", HOST])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(status) => Some(status.success()),
        Err(error) => (error.kind() == std::io::ErrorKind::NotFound).then_some(false),
    }
}

/// The active account in the settings of `gh`, which name it below the host.
fn account(hosts: &str) -> Option<String> {
    let mut lines = hosts
        .lines()
        .skip_while(|line| line.trim_end() != format!("{HOST}:"));
    lines.next()?;
    lines
        .take_while(|line| line.starts_with(' '))
        .find_map(|line| line.trim().strip_prefix("user:"))
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

fn hosts() -> Option<String> {
    let own = std::env::var_os("GH_CONFIG_DIR").map(std::path::PathBuf::from);
    let shared = || std::env::var_os("XDG_CONFIG_HOME").map(|home| Path::new(&home).join("gh"));
    let usual = || std::env::home_dir().map(|home| home.join(".config/gh"));
    let directory = own.or_else(shared).or_else(usual)?;
    std::fs::read_to_string(directory.join("hosts.yml")).ok()
}

pub fn find(gh: &Path) -> FoundSignIns {
    let signed_in = is_signed_in(gh);
    let offer = |way, risk: Option<&str>, credential: Option<&str>| SignInOffer {
        way,
        risk: risk.map(str::to_owned),
        exclusive: false,
        missing: None,
        fix: None,
        credential: credential.map(str::to_owned),
    };
    let one = FoundSignIn {
        name: "github".to_owned(),
        title: "GitHub sign-in of Git and gh".to_owned(),
        harnesses: Vec::new(),
        state: match signed_in {
            Some(true) => SignInState::SignedIn,
            Some(false) => SignInState::SignedOut,
            None => SignInState::Unknown,
        },
        reason: None,
        account: (signed_in == Some(true))
            .then(hosts)
            .flatten()
            .as_deref()
            .and_then(account),
        ends_at: None,
        fingerprint: None,
        sign_in: Some("gh auth login".to_owned()),
        sign_in_there: None,
        ways: vec![
            offer(SignInWay::Relay, None, None),
            offer(SignInWay::Token, None, Some("github")),
            offer(
                SignInWay::Copy,
                Some("Whoever gets it can change your repositories"),
                None,
            ),
        ],
    };
    FoundSignIns {
        sign_ins: vec![one],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_is_that_of_the_host() {
        let hosts =
            "other.example:\n    user: wrong\ngithub.com:\n    users:\n        me:\n    user: me\n";
        assert_eq!(account(hosts).as_deref(), Some("me"));
        assert_eq!(account("other.example:\n    user: wrong\n"), None);
        let none = find(Path::new("/nowhere/gh"));
        assert_eq!(none.sign_ins[0].state, SignInState::SignedOut);
    }
}
