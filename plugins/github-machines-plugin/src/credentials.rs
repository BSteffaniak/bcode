//! The GitHub sign-in that machines share: how it is made, checked and ended.
use crate::github::Failure;
use bcode_machine_models::credential::{
    CredentialCheck, CredentialEnd, CredentialKind, CredentialProgram, CredentialRevoked,
    CredentialStanding, CredentialSteps,
};
use std::{
    collections::BTreeMap,
    io::{ErrorKind, Write as _},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

/// Those that GitHub ends for whoever has them.
const ENDED_BY_PROGRAM: [&str; 5] = ["ghp_", "github_pat_", "gho_", "ghu_", "ghr_"];
/// How often it is asked whether it refuses a token that it agreed to end.
const LOOKS: u32 = 10;
/// How `gh` is told that the token shall last. Machines cannot renew one that ends after some hours,
/// as `gh` asks for since 2.108.0. Earlier versions take no option for it, but ignore a setting.
const SETTINGS: &str = "version: \"1\"\nexpiring_credentials: disabled\n";

/// What asks GitHub.
pub struct Credentials {
    curl: std::path::PathBuf,
    /// Between two looks.
    pause: Duration,
}

impl Default for Credentials {
    fn default() -> Self {
        Self {
            curl: "curl".into(),
            pause: Duration::from_secs(2),
        }
    }
}

/// What GitHub answered.
struct Answer {
    status: u16,
    /// Names in lower case.
    headers: BTreeMap<String, String>,
    body: String,
}

pub fn describe() -> CredentialKind {
    CredentialKind {
        kind: "github".to_owned(),
        title: "GitHub sign-in".to_owned(),
        used_by: "Git and gh".to_owned(),
        lasts_seconds: None,
        ending: Some(
            "GitHub cannot bring it back, and sends its owner a mail about it. It also ends \
             wherever else you use this token, such as for gh on this computer or in a CI, if you \
             piped it in"
                .to_owned(),
        ),
        by_hand: false,
        try_there: Some(
            "command -v gh >/dev/null || exit 3; gh api --hostname github.com user >/dev/null"
                .to_owned(),
        ),
    }
}

/// A sign-in with `gh` that leaves the user's own alone.
pub fn create(directory: &str) -> Result<CredentialSteps, Failure> {
    let settings = Path::new(directory).join("config.yml");
    std::fs::write(&settings, SETTINGS).map_err(|error| {
        Failure::new(
            "credential_failed",
            format!("{}: {error}", settings.display()),
        )
    })?;
    let gh = |args: &[&str]| CredentialProgram {
        program: "gh".to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        environment: [
            ("GH_CONFIG_DIR", directory),
            // An empty one counts as none.
            ("GH_TOKEN", ""),
            ("GITHUB_TOKEN", ""),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into(),
    };
    Ok(CredentialSteps {
        // With `https` it would offer to change this computer's Git settings.
        sign_in: gh(&[
            "auth",
            "login",
            "--hostname",
            "github.com",
            "--web",
            "--git-protocol",
            "ssh",
            "--skip-ssh-key",
            "--insecure-storage",
            "--scopes",
            "workflow",
        ]),
        secret: Some(gh(&["auth", "token", "--hostname", "github.com"])),
        note: Some(
            "Signing in to GitHub for your machines. Your own sign-in stays as it is.".to_owned(),
        ),
    })
}

const fn standing(standing: CredentialStanding, reason: Option<String>) -> CredentialCheck {
    CredentialCheck {
        standing,
        reason,
        account: None,
        ends_at: None,
        used_up: false,
        usable_at: None,
    }
}

/// The token in a file, if that has one. It becomes part of `curl`'s settings, so it can only have
/// letters that mean nothing there.
fn token(file: &str) -> Result<Option<String>, Failure> {
    let text = std::fs::read_to_string(file)
        .map_err(|error| Failure::new("credential_failed", format!("{file}: {error}")))?;
    let token = text.trim();
    let whole = token.len() >= 20
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    Ok(whole.then(|| token.to_owned()))
}

impl Credentials {
    pub fn check(&self, file: &str) -> Result<CredentialCheck, Failure> {
        let Some(token) = token(file)? else {
            let reason = "this is not a GitHub token".to_owned();
            return Ok(standing(CredentialStanding::Refused, Some(reason)));
        };
        Ok(self.ask(&token))
    }

    fn ask(&self, token: &str) -> CredentialCheck {
        let settings = format!(
            "url = \"https://api.github.com/user\"\nheader = \"Authorization: Bearer {token}\"\n"
        );
        let answer = match self.curl(&settings) {
            Ok(answer) => answer,
            Err(reason) => return standing(CredentialStanding::Unknown, Some(reason)),
        };
        match answer.status {
            200 => CredentialCheck {
                account: login(&answer.body),
                ends_at: (answer.headers)
                    .get("github-authentication-token-expiration")
                    .and_then(|text| time(text)),
                ..standing(CredentialStanding::Works, None)
            },
            401 => standing(
                CredentialStanding::Refused,
                Some("GitHub refuses it".to_owned()),
            ),
            status => standing(
                CredentialStanding::Unknown,
                Some(format!("GitHub answered with {status}")),
            ),
        }
    }

    pub fn revoke(&self, file: Option<&str>) -> Result<CredentialRevoked, Failure> {
        let token = file.map(token).transpose()?.flatten();
        let Some(token) = token else {
            return Ok(by_hand(
                "https://github.com/settings/applications",
                "“GitHub CLI” for a sign-in of `github-login`: revoking it there ends every sign-in \
                 of gh, also that of this computer. A token that you made yourself is on \
                 https://github.com/settings/tokens",
            ));
        };
        if !(ENDED_BY_PROGRAM.iter()).any(|prefix| token.starts_with(prefix)) {
            return Ok(by_hand(
                "https://github.com/settings/tokens",
                "the token that you gave to machines",
            ));
        }
        // It may have ended since, and only so many can be ended in an hour.
        if self.ask(&token).standing == CredentialStanding::Refused {
            return Ok(ended(CredentialEnd::Ended));
        }
        // GitHub takes this only from somebody who is not signed in.
        let settings = format!(
            "url = \"https://api.github.com/credentials/revoke\"\nrequest = \"POST\"\n\
             header = \"Content-Type: application/json\"\n\
             data = \"{{\\\"credentials\\\":[\\\"{token}\\\"]}}\"\n"
        );
        let failed = |reason: String| Failure::new("credential_failed", reason);
        match self.curl(&settings).map_err(failed)?.status {
            202 => {}
            403 | 429 => {
                return Err(failed(
                    "GitHub takes no more of this for now: it allows 60 requests in an hour"
                        .to_owned(),
                ));
            }
            status => return Err(failed(format!("GitHub answered with {status}"))),
        }
        // That it was accepted does not say that it was done.
        for look in 0..LOOKS {
            if look > 0 {
                std::thread::sleep(self.pause);
            }
            if self.ask(&token).standing == CredentialStanding::Refused {
                return Ok(ended(CredentialEnd::Ended));
            }
        }
        Ok(ended(CredentialEnd::Accepted))
    }

    /// Ask with these settings, which hold the token: arguments could be seen by others. No answer
    /// of GitHub gets into an error.
    fn curl(&self, settings: &str) -> Result<Answer, String> {
        let mut child = Command::new(&self.curl)
            // The user's own settings could log it.
            .args(["--disable", "--config", "-", "--silent", "--include"])
            .args(["--suppress-connect-headers", "--max-time", "30"])
            .args(["--header", "Accept: application/vnd.github+json"])
            .args(["--header", "X-GitHub-Api-Version: 2026-03-10"])
            .args(["--user-agent", "Bcode"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| match error.kind() {
                ErrorKind::NotFound => "install curl first".to_owned(),
                _ => format!("could not run curl: {error}"),
            })?;
        if let Some(mut input) = child.stdin.take() {
            // One that ends without reading it fails below.
            let _ = input.write_all(settings.as_bytes());
        }
        let output = child.wait_with_output().map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err("GitHub could not be reached".to_owned());
        }
        answer(&String::from_utf8_lossy(&output.stdout))
            .ok_or_else(|| "GitHub gave an unexpected answer".to_owned())
    }
}

const fn ended(end: CredentialEnd) -> CredentialRevoked {
    CredentialRevoked {
        end,
        page: None,
        look_for: None,
    }
}

fn by_hand(page: &str, look_for: &str) -> CredentialRevoked {
    CredentialRevoked {
        end: CredentialEnd::ByHand,
        page: Some(page.to_owned()),
        look_for: Some(look_for.to_owned()),
    }
}

fn answer(text: &str) -> Option<Answer> {
    let text = text.replace('\r', "");
    let mut rest = &*text;
    loop {
        let (head, body) = rest.split_once("\n\n")?;
        let mut lines = head.lines();
        let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
        // Such as the one that asks to go on.
        if (100..200).contains(&status) {
            rest = body;
            continue;
        }
        let headers = lines.filter_map(|line| line.split_once(':'));
        let headers =
            headers.map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()));
        return Some(Answer {
            status,
            headers: headers.collect(),
            body: body.to_owned(),
        });
    }
}

/// It becomes part of a settings file.
fn login(body: &str) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    let login = body.get("login")?.as_str()?;
    let plain = |letter: char| letter.is_ascii_alphanumeric() || "-_".contains(letter);
    login.chars().all(plain).then(|| login.to_owned())
}

/// As in `2026-12-27 09:30:00 UTC` or with `+0100`.
fn time(text: &str) -> Option<u64> {
    let text = text.replace("UTC", "+0000");
    let time = chrono::DateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S %z").ok()?;
    time.timestamp().try_into().ok()
}

#[cfg(all(test, unix))]
#[path = "credentials_tests.rs"]
mod tests;
