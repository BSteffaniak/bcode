//! Finds keys that somebody wrote into settings, to tell of them by name and never by value.
use crate::share::key_path;
use toml::{Table, Value};

/// How the names of settings end that hold a secret. One that names a variable or a file, such as
/// `api_key_env`, ends in another way.
const NAMES: [&str; 11] = [
    "accesskey",
    "apikey",
    "authkey",
    "authorization",
    "passphrase",
    "passwd",
    "password",
    "privatekey",
    "secret",
    "secretkey",
    "token",
];
/// How keys of common services begin, whatever the setting is called.
const BEGINNINGS: [&str; 9] = [
    "AKIA",
    "AIza",
    "github_pat_",
    "gho_",
    "ghp_",
    "glpat-",
    "npm_",
    "sk-",
    "xoxb-",
];
/// A word with such a beginning is only a key when it is at least this long.
const SHORTEST: usize = 20;

/// The names of the settings in this TOML that seem to hold a key.
pub fn keys(settings: &str) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(table) = settings.parse::<Table>() {
        look_in(&table, "", &mut names);
    }
    names
}

fn look_in(table: &Table, above: &str, names: &mut Vec<String>) {
    for (name, value) in table {
        look_at(value, &key_path(above, name), is_of_secret(name), names);
    }
}

fn look_at(value: &Value, path: &str, is_secret: bool, names: &mut Vec<String>) {
    match value {
        // What is in it says itself what it is, such as a reference to a variable.
        Value::Table(table) => look_in(table, &format!("{path}."), names),
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                look_at(value, &format!("{path}[{index}]"), is_secret, names);
            }
        }
        Value::String(text) if holds_key(text, is_secret) => names.push(path.to_owned()),
        _ => {}
    }
}

fn is_of_secret(name: &str) -> bool {
    let letters = name.chars().filter(char::is_ascii_alphanumeric);
    let name: String = letters.map(|letter| letter.to_ascii_lowercase()).collect();
    NAMES.iter().any(|end| name.ends_with(end))
}

fn holds_key(text: &str, is_secret: bool) -> bool {
    let text = text.trim();
    let bearer = text
        .split_once(' ')
        .filter(|(scheme, _)| ["basic", "bearer"].contains(&&*scheme.to_ascii_lowercase()));
    let (is_secret, text) = bearer.map_or((is_secret, text), |(scheme, rest)| {
        // “Basic” is an ordinary word too.
        (is_secret || scheme.eq_ignore_ascii_case("bearer"), rest)
    });
    // A variable stands for the key.
    if text.is_empty() || text.starts_with('$') {
        return false;
    }
    is_secret || has_password(text) || text.split(|it: char| !is_of_key(it)).any(is_known)
}

const fn is_of_key(letter: char) -> bool {
    letter.is_ascii_alphanumeric() || matches!(letter, '-' | '_')
}

fn is_known(word: &str) -> bool {
    word.len() >= SHORTEST && BEGINNINGS.iter().any(|begins| word.starts_with(begins))
}

/// Whether it is an address with a password.
fn has_password(text: &str) -> bool {
    let Some((_, rest)) = text.split_once("://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let user = host.rsplit_once('@').map(|(user, _)| user);
    let password = user.and_then(|user| user.split_once(':'));
    password.is_some_and(|(_, password)| !password.is_empty() && !password.starts_with('$'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_found_by_their_name_or_look() {
        let found = keys(
            r#"
            webhook = { token = "abc", bind = "127.0.0.1:1" }
            [providers.one]
            api_key = "abc"
            base = "https://me:pass@example.com/v1"
            [providers.one.headers]
            Authorization = "Bearer abc"
            "X-Api-Key" = "abc"
            x-other = "Bearer abc"
            [tool]
            args = ["--with", "sk-0123456789abcdef0123"]
            env = { OPENAI_API_KEY = "abc" }
            "#,
        );
        let mut expected = [
            "webhook.token",
            "providers.one.api_key",
            "providers.one.base",
            "providers.one.headers.Authorization",
            "providers.one.headers.X-Api-Key",
            "providers.one.headers.x-other",
            "tool.args[1]",
            "tool.env.OPENAI_API_KEY",
        ];
        expected.sort_unstable();
        let mut found: Vec<_> = found.iter().map(String::as_str).collect();
        found.sort_unstable();
        assert_eq!(found, expected);
    }

    #[test]
    fn what_only_points_to_a_key_is_none() {
        let found = keys(
            r#"
            api_key_env = "OPENAI_API_KEY"
            token_env = { "github.com" = "MY_TOKEN" }
            token_file = "~/.token"
            max_tokens = 4096
            password = ""
            model = "sk-small"
            base = "https://me@example.com"
            api_key = { env = "OPENAI_API_KEY" }
            [headers]
            Authorization = "Bearer $TOKEN"
            token = "${TOKEN}"
            [keys]
            next = "ctrl+n"
            "#,
        );
        assert_eq!(found, Vec::<String>::new());
    }
}
