//! Decides which page addresses may be sent to a third-party reader service.

use reqwest::Url;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Name endings that are never public.
const PRIVATE_SUFFIXES: &[&str] = &[
    "localhost",
    "local",
    "localdomain",
    "internal",
    "intranet",
    "private",
    "corp",
    "home",
    "lan",
    "arpa",
    "test",
    "invalid",
    "onion",
    "ts.net",
];

/// Parameter names, without separators, that hold a secret when a name contains them.
const SECRET_NAME_PARTS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "signature",
    "credential",
    "apikey",
    "accesskey",
    "privatekey",
    "authkey",
    "session",
    "oauth",
    "jwt",
    "saml",
];

/// Parameter names, without separators, that hold a secret when a name equals them.
const SECRET_NAMES: &[&str] = &[
    "auth",
    "authorization",
    "code",
    "hash",
    "hmac",
    "invite",
    "key",
    "otp",
    "pass",
    "pin",
    "pw",
    "pwd",
    "sid",
    "sig",
    "sign",
    "ticket",
];

/// How well-known services begin their tokens.
const SECRET_VALUE_PREFIXES: &[&str] = &[
    "eyJ",
    "sk-",
    "sk_",
    "pk_",
    "rk_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxs-",
    "AKIA",
    "ASIA",
    "AIza",
    "ya29.",
    "npm_",
    "hf_",
];

const RANDOM_VALUE_MIN_CHARS: usize = 24;

/// Why `address` itself may not go to a reader service, or `None` when nothing in it forbids that.
///
/// The addresses its host name resolves to are for the caller to check with [`is_public_ip`].
pub fn refusal(address: &str) -> Option<&'static str> {
    let Ok(url) = Url::parse(address) else {
        return Some("it could not be read");
    };
    if !has_public_host(&url) {
        return Some("it is on a local or private host");
    }
    carries_secret(&url).then_some("it may contain a password or token")
}

/// Whether `url` has a user part, or a parameter or path segment that looks like a secret.
pub fn carries_secret(url: &Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return true;
    }
    let fragment = url.fragment().map(|fragment| {
        // A client-side route may put its own query into the fragment.
        let query = fragment.rsplit(['?', '!']).next().unwrap_or(fragment);
        let mut parsed = url.clone();
        parsed.set_query(Some(query));
        parsed
    });
    url.query_pairs()
        .chain(fragment.iter().flat_map(Url::query_pairs))
        .any(|(name, value)| is_secret_parameter(&name, &value))
        || url
            .path()
            .split('/')
            .flat_map(|segment| segment.split(';').skip(1))
            .filter_map(|parameter| parameter.split_once('='))
            .any(|(name, value)| is_secret_parameter(name, value))
        || url.path().split('/').any(has_secret_prefix)
}

fn is_secret_parameter(name: &str, value: &str) -> bool {
    let plain_name = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    SECRET_NAMES.contains(&plain_name.as_str())
        || SECRET_NAME_PARTS
            .iter()
            .any(|part| plain_name.contains(part))
        // A parameter without a value, `?<token>`, is all name.
        || [name, value].into_iter().any(|text| {
            has_secret_prefix(text) || looks_random(text) || is_refused_address(text)
        })
}

/// Whether a parameter holds an address, such as a redirect target, that is itself refused.
fn is_refused_address(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")) && refusal(text).is_some()
}

fn has_secret_prefix(text: &str) -> bool {
    text.len() >= 16
        && SECRET_VALUE_PREFIXES
            .iter()
            .any(|prefix| text.starts_with(prefix))
}

/// Long, unbroken and mixing letters with digits: a random identifier rather than words.
fn looks_random(text: &str) -> bool {
    text.len() >= RANDOM_VALUE_MIN_CHARS
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_+/=.~".contains(&byte))
        && text
            .split(['-', '_', '.', '/'])
            .any(|run| run.len() >= 8 && has_letter_and_digit(run))
}

fn has_letter_and_digit(text: &str) -> bool {
    text.bytes().any(|byte| byte.is_ascii_digit())
        && text.bytes().any(|byte| byte.is_ascii_alphabetic())
}

fn has_public_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(address) = literal.parse::<IpAddr>() {
        return is_public_ip(address);
    }
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    // A name without a dot is completed by the local search domain.
    name.contains('.')
        && !PRIVATE_SUFFIXES.iter().any(|suffix| {
            name.strip_suffix(suffix)
                .is_some_and(|rest| rest.ends_with('.'))
        })
}

/// Whether `address` is reachable on the public internet.
pub const fn is_public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => is_public_ipv6(address),
    }
}

const fn is_public_ipv4(address: Ipv4Addr) -> bool {
    !matches!(
        address.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

const fn is_public_ipv6(address: Ipv6Addr) -> bool {
    match address.segments() {
        // IPv4 addresses, mapped or translated by NAT64.
        [0, 0, 0, 0, 0, 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low]
        // 6to4.
        | [0x2002, high, low, ..] => is_public_ipv4(embedded(high, low)),
        // Teredo and other protocol assignments, and documentation.
        [0x2001, 0..=0x1ff | 0xdb8, ..] => false,
        // Only 2000::/3 is assigned for global use.
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

const fn embedded(high: u16, low: u16) -> Ipv4Addr {
    let [a, b] = high.to_be_bytes();
    let [c, d] = low.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses_are_allowed() {
        for address in [
            "https://example.com/docs?page=2&lang=en",
            "https://example.com/search?q=rust+async+runtime",
            "https://example.com/article?author=someone&utm_source=weekly-newsletter-for-readers",
            "https://news.example.org/2026/12/a-very-long-title-with-many-words#section",
            "https://github.com/a/b/commit/0123456789abcdef0123456789abcdef01234567",
            "https://8.8.8.8/",
            "https://[2606:4700::1111]/",
            "https://example.com/?next=https://example.org/page",
        ] {
            assert_eq!(refusal(address), None, "{address}");
        }
    }

    #[test]
    fn local_and_private_hosts_are_refused() {
        for address in [
            "http://localhost:3000/",
            "http://LOCALHOST./",
            "http://app.localhost/",
            "http://printer.local/",
            "http://wiki.corp/",
            "http://wiki/",
            "http://api.internal/",
            "http://router.home.arpa/",
            "http://box.tail1234.ts.net/",
            "http://127.0.0.1/",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://0.0.0.0/",
            "http://10.1.2.3/",
            "http://172.31.0.1/",
            "http://192.168.1.1/",
            "http://100.100.1.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/",
            "http://[::]/",
            "http://[fe80::1]/",
            "http://[fd00::1]/",
            "http://[::ffff:192.168.0.1]/",
            "http://[64:ff9b::10.0.0.1]/",
            "http://[2002:c0a8:0101::1]/",
            "https://example.com/?next=http://10.0.0.1/admin",
            "not an address",
        ] {
            assert!(refusal(address).is_some(), "{address}");
        }
    }

    #[test]
    fn addresses_with_secrets_are_refused() {
        for address in [
            "https://user@example.com/",
            "https://user:pw@example.com/",
            "https://example.com/?access_token=x",
            "https://example.com/?api-key=x",
            "https://example.com/?API%5Fkey=x",
            "https://example.com/?X-Amz-Signature=x",
            "https://example.com/?sig=x",
            "https://example.com/?key=x",
            "https://example.com/cb?code=x",
            "https://example.com/?d=eyJhbGciOiJIUzI1NiJ9.e30.abc",
            "https://example.com/?share=0a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "https://example.com/?0a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "https://example.com/page;jsessionid=x",
            "https://example.com/hook/xoxb-0123456789-abcdef",
            "https://example.com/#access_token=x",
            "https://example.com/#/route?token=x",
            "https://example.com/?next=https%3A%2F%2Fexample.org%2F%3Ftoken%3Dx",
        ] {
            assert!(refusal(address).is_some(), "{address}");
        }
    }
}
