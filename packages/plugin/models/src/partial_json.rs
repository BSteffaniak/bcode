//! Reading tool arguments while they stream.
//!
//! A request draft carries the arguments a model has written so far: JSON that may stop
//! anywhere, inside a string, an escape or a `\\u` sequence. These helpers decode what is
//! complete enough to show, never inventing text.

use std::collections::BTreeMap;

/// The string-valued members of a JSON object whose text may stop anywhere, decoded.
///
/// A string cut off mid-way is decoded up to its last complete character (an escape split mid-way,
/// `\u` sequences included, is left out); members after it are not reached. A string cut between
/// the two `\u` escapes of a surrogate pair is omitted entirely.
#[must_use]
pub fn partial_json_object_strings(input: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let mut cursor = input
        .char_indices()
        .find(|(_, character)| !character.is_whitespace())
        .map_or(input.len(), |(index, _)| index);
    if input[cursor..].starts_with('{') {
        cursor = cursor.saturating_add(1);
    }
    loop {
        cursor = skip_json_whitespace(input, cursor);
        if cursor >= input.len() || input[cursor..].starts_with('}') {
            break;
        }
        let Some((key, after_key, true)) = parse_json_string_at(input, cursor) else {
            break;
        };
        cursor = skip_json_whitespace(input, after_key);
        if !input[cursor..].starts_with(':') {
            break;
        }
        cursor = skip_json_whitespace(input, cursor.saturating_add(1));
        if input[cursor..].starts_with('"') {
            let Some((value, after_value, complete)) = parse_json_string_at(input, cursor) else {
                break;
            };
            fields.insert(key, value);
            cursor = after_value;
            if !complete {
                break;
            }
        } else {
            cursor = skip_json_value(input, cursor);
        }
        cursor = skip_json_whitespace(input, cursor);
        if input[cursor..].starts_with(',') {
            cursor = cursor.saturating_add(1);
        } else {
            break;
        }
    }
    fields
}

/// The members of a JSON object (or the elements of an array, with empty keys) whose text may
/// stop anywhere, as raw value slices, in order.
///
/// A value cut off mid-way is returned as the last
/// member, its slice running to the end of the text (empty when the text stops before the value
/// of an object member). Parsing stops at a key that is not complete; at most 1024 members are
/// returned.
#[must_use]
pub fn partial_json_members(input: &str, array: bool) -> Vec<(String, &str)> {
    let mut cursor = skip_json_whitespace(input, 0);
    let opening = if array { '[' } else { '{' };
    if !input[cursor..].starts_with(opening) {
        return Vec::new();
    }
    cursor += 1;
    let mut members = Vec::new();
    while members.len() < 1024 {
        cursor = skip_json_whitespace(input, cursor);
        if cursor == input.len() || input[cursor..].starts_with(['}', ']']) {
            break;
        }
        let key = if array {
            String::new()
        } else {
            let Some((key, end, true)) = parse_json_string_at(input, cursor) else {
                break;
            };
            cursor = skip_json_whitespace(input, end);
            if !input[cursor..].starts_with(':') {
                break;
            }
            cursor = skip_json_whitespace(input, cursor + 1);
            key
        };
        let end = skip_json_value(input, cursor);
        members.push((key, &input[cursor..end]));
        cursor = skip_json_whitespace(input, end);
        if !input[cursor..].starts_with(',') {
            break;
        }
        cursor += 1;
    }
    members
}

/// Decode the body of a JSON string (after its opening quote) that may stop anywhere: up to its
/// closing quote, or up to the last complete character when it was cut off.
///
/// Returns `None` when that text does not decode, for example when it was cut between the two
/// `\u` escapes of a surrogate pair.
#[must_use]
pub fn decode_partial_json_string(encoded: &str) -> Option<String> {
    let mut escaped = false;
    let mut unicode_digits = 0_u8;
    let mut end = encoded.len();
    for (index, character) in encoded.char_indices() {
        if unicode_digits > 0 {
            if !character.is_ascii_hexdigit() {
                end = index;
                break;
            }
            unicode_digits = unicode_digits.saturating_sub(1);
            continue;
        }
        if escaped {
            if character == 'u' {
                unicode_digits = 4;
            }
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => {
                end = index;
                break;
            }
            _ => {}
        }
    }
    let mut fragment = encoded[..end].to_owned();
    if unicode_digits > 0 {
        let keep = fragment
            .len()
            .saturating_sub(usize::from(4 - unicode_digits));
        fragment.truncate(keep.saturating_sub(2));
    } else if escaped {
        fragment.pop();
    }
    serde_json::from_str::<String>(&format!("\"{fragment}\"")).ok()
}

fn skip_json_whitespace(input: &str, cursor: usize) -> usize {
    input[cursor..]
        .char_indices()
        .find(|(_, character)| !character.is_whitespace())
        .map_or(input.len(), |(offset, _)| cursor.saturating_add(offset))
}

fn parse_json_string_at(input: &str, start: usize) -> Option<(String, usize, bool)> {
    let encoded = input.get(start..)?.strip_prefix('"')?;
    let mut escaped = false;
    for (offset, character) in encoded.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => {
                let end = start.saturating_add(1).saturating_add(offset);
                let token = input.get(start..=end)?;
                let value = serde_json::from_str::<String>(token).ok()?;
                return Some((value, end.saturating_add(1), true));
            }
            _ => {}
        }
    }
    decode_partial_json_string(encoded).map(|value| (value, input.len(), false))
}

fn skip_json_value(input: &str, start: usize) -> usize {
    let mut in_string = false;
    let mut escaped = false;
    let mut depth = 0_u32;
    for (offset, character) in input[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else {
                match character {
                    '\\' => escaped = true,
                    '"' => in_string = false,
                    _ => {}
                }
            }
            continue;
        }
        match character {
            '"' => in_string = true,
            '{' | '[' => depth = depth.saturating_add(1),
            '}' | ']' if depth > 0 => depth = depth.saturating_sub(1),
            ']' | ',' | '}' if depth == 0 => return start.saturating_add(offset),
            _ => {}
        }
    }
    input.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_decode_up_to_the_last_complete_character_at_every_cut() {
        let full =
            r#"{"title":"Caf\u00e9 \"plan\"","html":"<p>line\nnext \ud83d\ude00</p>","n":3}"#;
        let complete = partial_json_object_strings(full);
        assert_eq!(complete["title"], "Café \"plan\"");
        assert_eq!(complete["html"], "<p>line\nnext 😀</p>");
        for (cut, _) in full.char_indices() {
            let fields = partial_json_object_strings(&full[..cut]);
            for (key, value) in &fields {
                let expected = &complete[key];
                assert!(
                    expected.starts_with(value.as_str()),
                    "cut {cut}: {key} = {value:?} is not a prefix of {expected:?}"
                );
            }
        }
    }

    #[test]
    fn members_return_raw_values_until_the_text_stops() {
        let members =
            partial_json_members(r#"{"a":"x","patch":{"element_id":"e","html":"<p>"#, false);
        assert_eq!(members[0], ("a".to_owned(), "\"x\""));
        assert_eq!(members[1].0, "patch");
        let patch = partial_json_object_strings(members[1].1);
        assert_eq!(patch["element_id"], "e");
        assert_eq!(patch["html"], "<p>");
        assert_eq!(decode_partial_json_string("ab\\u00"), Some("ab".to_owned()));
        assert_eq!(decode_partial_json_string("ab\\"), Some("ab".to_owned()));
    }
}
