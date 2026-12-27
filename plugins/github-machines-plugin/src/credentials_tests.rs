use super::*;
use std::os::unix::fs::PermissionsExt as _;

/// A `curl` that logs its arguments and, apart from them, its input. It takes a token until so many
/// looks after it agreed to end it.
const CURL: &str = r#"#!/bin/sh
cd "${0%/*}" || exit 9
echo "$*" >>args
input=$(cat)
printf '%s\n' "$input" >>input
say() { printf 'HTTP/2 %s \r\nServer: x\r\n%s\r\n%s' "$1" "$2" "$3"; }
[ ! -e offline ] || exit 6
case $input in
*credentials/revoke*)
    case $input in *Authorization*) say 403 '' ''; exit ;; esac
    [ "$(cat answers)" = 202 ] && : >agreed
    say "$(cat answers)" '' '{"message":"no such gho_0123456789abcdefABCD"}' ;;
*)
    if [ -e agreed ]; then
        echo x >>looks
        [ "$(wc -l <looks)" -le "$(cat after)" ] || { say 401 '' '{}'; exit; }
    fi
    say "$(cat user)" 'GitHub-Authentication-Token-Expiration: 2027-01-02 03:04:05 UTC
' '{"login":"me","id":1}' ;;
esac
"#;

const TOKEN: &str = "gho_0123456789abcdefABCD";

struct Service {
    directory: tempfile::TempDir,
    credentials: Credentials,
}

impl Service {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("directory");
        let curl = directory.path().join("curl");
        std::fs::write(&curl, CURL).expect("program");
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let service = Self {
            directory,
            credentials: Credentials {
                curl,
                pause: Duration::ZERO,
            },
        };
        for (file, text) in [("user", "200"), ("answers", "202"), ("after", "2")] {
            service.write(file, text);
        }
        service.write("token", &format!("{TOKEN}\n"));
        service
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.directory.path().join(file), text).expect("written");
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.directory.path().join(file)).unwrap_or_default()
    }

    fn token(&self) -> String {
        let file = self.directory.path().join("token");
        file.to_str().expect("text").to_owned()
    }

    fn check(&self) -> CredentialCheck {
        self.credentials.check(&self.token()).expect("check")
    }

    fn revoke(&self) -> Result<CredentialRevoked, Failure> {
        self.credentials.revoke(Some(&self.token()))
    }
}

#[test]
fn whoever_ends_one_hears_that_it_may_be_used_elsewhere() {
    let ending = describe().ending.expect("a warning");
    for place in ["wherever else", "gh on this computer", "CI"] {
        assert!(ending.contains(place), "{ending}");
    }
}

#[test]
fn a_check_tells_whose_it_is_and_when_it_ends() {
    let service = Service::new();
    let check = service.check();
    assert_eq!(check.standing, CredentialStanding::Works);
    assert_eq!(check.account.as_deref(), Some("me"));
    assert_eq!(check.ends_at, Some(1_798_859_045));
    // Only GitHub's refusal is one.
    for (status, standing) in [
        ("401", CredentialStanding::Refused),
        ("403", CredentialStanding::Unknown),
        ("502", CredentialStanding::Unknown),
    ] {
        service.write("user", status);
        assert_eq!(service.check().standing, standing, "{status}");
    }
    service.write("offline", "");
    assert_eq!(service.check().standing, CredentialStanding::Unknown);
    service.write("token", "gho_0123456789\"\nurl = \"x");
    assert_eq!(service.check().standing, CredentialStanding::Refused);
    assert!(!service.read("args").contains("gho_"));
}

#[test]
fn it_has_ended_only_when_github_refuses_it() {
    let service = Service::new();
    assert_eq!(service.revoke().expect("ended").end, CredentialEnd::Ended);
    assert_eq!(service.read("looks").lines().count(), 3);
    assert!(service.read("input").contains(TOKEN));
    assert!(!service.read("args").contains("gho_"));
    // Again: it needs none of the few requests.
    service.write("input", "");
    assert_eq!(service.revoke().expect("ended").end, CredentialEnd::Ended);
    assert!(!service.read("input").contains("revoke"));

    let slow = Service::new();
    slow.write("after", "999");
    assert_eq!(slow.revoke().expect("agreed").end, CredentialEnd::Accepted);
}

#[test]
fn a_failure_says_why_and_not_what() {
    let service = Service::new();
    for (status, why) in [("429", "60 requests"), ("422", "answered with 422")] {
        service.write("answers", status);
        let failure = service.revoke().expect_err("refused").message;
        assert!(
            failure.contains(why) && !failure.contains("gho_"),
            "{failure}"
        );
    }
    service.write("offline", "");
    let failure = service.revoke().expect_err("offline").message;
    assert_eq!(failure, "GitHub could not be reached");
}

#[test]
fn what_no_program_can_end_is_on_a_page() {
    let service = Service::new();
    let lost = service.credentials.revoke(None).expect("page");
    assert_eq!(lost.end, CredentialEnd::ByHand);
    assert!(lost.page.is_some() && lost.look_for.is_some());
    service.write("token", "0123456789abcdef0123456789abcdef01234567");
    assert_eq!(service.revoke().expect("page").end, CredentialEnd::ByHand);
    assert_eq!(service.read("args"), "");
}

#[test]
fn a_new_one_is_asked_to_last() {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().to_str().expect("text");
    let steps = create(path).expect("steps");
    assert_eq!(steps.sign_in.environment["GH_CONFIG_DIR"], path);
    assert_eq!(steps.sign_in.environment["GH_TOKEN"], "");
    let settings = std::fs::read_to_string(directory.path().join("config.yml")).expect("settings");
    assert!(settings.contains("expiring_credentials: disabled"));
}
