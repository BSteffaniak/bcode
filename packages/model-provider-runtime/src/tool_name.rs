//! Tool names in the form every provider accepts.
use std::fmt::Write as _;

use sha2::{Digest as _, Sha256};

/// Longest name that all providers accept.
const MAX_WIRE_TOOL_NAME_CHARS: usize = 64;
/// Hex digits that keep shortened names apart.
const SHORTENED_NAME_DIGEST_CHARS: usize = 8;
/// Name sent for a call the model made without one.
const UNNAMED_TOOL: &str = "unknown_tool";

/// The name a provider is given for the tool `name`, both in its definition and in its calls.
///
/// Providers accept 1 to 64 ASCII letters, digits, `_` and `-`. Other characters become `_`. A
/// longer name is cut and ends with a digest of the whole name, so tools that begin alike stay
/// apart. An empty name, which only a model makes up, becomes `unknown_tool`.
#[must_use]
pub fn wire_tool_name(name: &str) -> String {
    if name.is_empty() {
        return UNNAMED_TOOL.to_owned();
    }
    let mut wire = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if wire.len() > MAX_WIRE_TOOL_NAME_CHARS {
        let digest = Sha256::digest(name.as_bytes());
        let digest = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        wire.truncate(MAX_WIRE_TOOL_NAME_CHARS - SHORTENED_NAME_DIGEST_CHARS - 1);
        let _ = write!(wire, "_{digest:08x}");
    }
    wire
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_always_valid_and_long_ones_stay_apart() {
        assert_eq!(wire_tool_name("filesystem.read"), "filesystem_read");
        assert_eq!(wire_tool_name(""), "unknown_tool");
        let longest = "x".repeat(64);
        assert_eq!(wire_tool_name(&longest), longest);

        let first = wire_tool_name(&format!("{longest}.first"));
        let second = wire_tool_name(&format!("{longest}.second"));
        assert_eq!((first.len(), second.len()), (64, 64));
        assert_ne!(first, second);
        assert_eq!(first, wire_tool_name(&format!("{longest}.first")));
        assert_eq!(wire_tool_name(&"ä".repeat(100)).len(), 64);
    }
}
