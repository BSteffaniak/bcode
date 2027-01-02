//! The environment Claude Code runs in.
//!
//! It gets what a terminal would give it to sign in with and to reach its service, and nothing
//! else of the daemon's. The values are never logged. A login handoff reports those that are
//! not for signing in as part of its plan.
use std::collections::BTreeMap;

/// What any program needs, and how it reaches the network.
const BASIC: [&str; 19] = [
    "HOME",
    "USER",
    "PATH",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "SYSTEMROOT",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "CLAUDE_CODE_CERT_STORE",
    "CLAUDE_CODE_CLIENT_CERT",
    "CLAUDE_CODE_CLIENT_KEY",
    "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
];

/// Families of variables that choose and configure a sign-in. Services keep adding to them.
const SIGN_IN_PREFIXES: [&str; 8] = [
    "ANTHROPIC_",
    "AWS_",
    "AZURE_",
    "CLAUDE_CODE_SKIP_",
    "CLAUDE_CODE_USE_",
    "CLOUDSDK_",
    "GOOGLE_",
    "VERTEX_",
];

const SIGN_IN: [&str; 8] = [
    "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
    "CLAUDE_CODE_AWS_CHAIN_RESOLVE_TIMEOUT_MS",
    "CLAUDE_CODE_CUSTOM_HEADERS_HELPER_TTL_MS",
    "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY",
    "CLAUDE_CODE_GOOGLE_CREDENTIAL_HOSTS",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLOUD_ML_REGION",
    "GCLOUD_PROJECT",
];

fn is_basic(name: &str) -> bool {
    BASIC.contains(&name)
}

/// Whether a variable chooses, configures or is a sign-in.
pub fn is_sign_in(name: &str) -> bool {
    SIGN_IN.contains(&name)
        || SIGN_IN_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// The daemon's variables Claude Code gets, with those for signing in only when wanted.
pub fn launch(sign_in: bool) -> BTreeMap<String, String> {
    let variables = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    select(variables, sign_in)
}

fn select(
    variables: impl Iterator<Item = (String, String)>,
    sign_in: bool,
) -> BTreeMap<String, String> {
    variables
        .filter(|(name, _)| is_basic(name) || (sign_in && is_sign_in(name)))
        .collect()
}

/// What is left of a launch environment for signing in to an account, which must not use another
/// sign-in's credential.
pub fn for_login(environment: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    environment
        .iter()
        .filter(|(name, _)| is_basic(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str], sign_in: bool) -> Vec<String> {
        let variables = names.iter().map(|name| ((*name).into(), "value".into()));
        select(variables, sign_in).into_keys().collect()
    }

    #[test]
    fn every_documented_sign_in_reaches_claude_code() {
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "ANTHROPIC_PROFILE",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_USE_ANTHROPIC_AWS",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
            "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_PROFILE",
            "AWS_REGION",
            "CLOUD_ML_REGION",
            "VERTEX_REGION_CLAUDE_4_5_SONNET",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "ANTHROPIC_FOUNDRY_RESOURCE",
            "AZURE_CLIENT_ID",
        ] {
            assert_eq!(names(&[name], true), [name]);
            assert!(names(&[name], false).is_empty(), "{name}");
        }
    }

    #[test]
    fn unrelated_variables_and_an_outer_session_stay_out() {
        let outer = [
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "BCODE_SOCKET",
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CONFIG_DIR",
        ];
        assert_eq!(names(&outer, true), [""; 0]);
        assert_eq!(
            names(&["HOME", "HTTPS_PROXY"], false),
            ["HOME", "HTTPS_PROXY"]
        );
    }

    #[test]
    fn signing_in_uses_no_other_credential() {
        let variables = ["HOME", "HTTPS_PROXY", "ANTHROPIC_API_KEY"];
        let launch = select(
            variables
                .iter()
                .map(|name| ((*name).into(), "value".into())),
            true,
        );
        assert_eq!(launch.len(), 3);
        let login: Vec<_> = for_login(&launch).into_keys().collect();
        assert_eq!(login, ["HOME", "HTTPS_PROXY"]);
    }
}
