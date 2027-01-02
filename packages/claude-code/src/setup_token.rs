//! The token that `claude setup-token` prints, which signs in to a subscription elsewhere.

/// What it starts with. An API key does not.
pub const SETUP_TOKEN_PREFIX: &str = "sk-ant-oat";
/// Shorter ones were cut off while copying.
pub const SETUP_TOKEN_LENGTH: usize = 80;

/// The token in this text.
///
/// # Errors
///
/// * The text is something else, or a token missing its start or cut to under 80 characters
pub fn parse_setup_token(text: &str) -> Result<String, String> {
    let token = text.trim();
    let whole = token.len() >= SETUP_TOKEN_LENGTH
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
    if token.starts_with(SETUP_TOKEN_PREFIX) && whole {
        Ok(token.to_owned())
    } else {
        Err(format!(
            "this is not a whole token from `claude setup-token`, which starts with {SETUP_TOKEN_PREFIX}"
        ))
    }
}
