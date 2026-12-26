//! The text of a message a page proposes to its session.
//!
//! A page's content may come from anywhere, so its message is only ever shown to the reader,
//! who sends or discards it. The text is what the reader sees and what is sent, so characters a
//! reader cannot see are left out.

/// Most bytes of a message's body; a longer one is truncated. The heading and the truncation
/// mark come on top.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

/// Whether a reader cannot tell that `c` is there, or `c` reorders the text around it.
///
/// Joiners and the variation selectors of emoji and scripts stay: text needs them.
const fn is_hidden(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\t'))
        || matches!(
            c,
            '\u{ad}'
                | '\u{61c}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{180e}'
                | '\u{200b}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

/// The message page `page_id` proposes: a heading that names the page and `what` it did, then
/// `body` without hidden characters, truncated to [`MAX_MESSAGE_BYTES`].
#[must_use]
pub fn message_text(page_id: &str, what: &str, body: &str) -> String {
    let body = body.replace("\r\n", "\n");
    let body = body.chars().filter(|c| !is_hidden(*c)).collect::<String>();
    let body = body.trim();
    let end = body.floor_char_boundary(MAX_MESSAGE_BYTES);
    let mark = if end < body.len() {
        "\n… (truncated)"
    } else {
        ""
    };
    format!("[page {page_id} {what}]\n{}{mark}", &body[..end])
}

/// The message of a `bcode.send(value)` call, given the value as JSON: a string as it is, any
/// other value as formatted JSON.
#[must_use]
pub fn sent_message(page_id: &str, payload: &str) -> String {
    let body = match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(serde_json::Value::String(text)) => text,
        Ok(serde_json::Value::Null) | Err(_) => payload.to_owned(),
        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_else(|_| payload.to_owned()),
    };
    message_text(page_id, "sent", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_values_become_labelled_bounded_messages() {
        assert_eq!(
            sent_message("ask", "\"ship it\""),
            "[page ask sent]\nship it"
        );
        assert_eq!(
            sent_message("ask", "{\"a\":1}"),
            "[page ask sent]\n{\n  \"a\": 1\n}"
        );
        assert_eq!(sent_message("ask", "null"), "[page ask sent]\nnull");
        let big = message_text("ask", "sent", &"é".repeat(MAX_MESSAGE_BYTES));
        assert!(big.len() < MAX_MESSAGE_BYTES + 64 && big.ends_with("(truncated)"));
    }

    #[test]
    fn the_text_holds_nothing_the_reader_cannot_see() {
        let hidden = "a\u{e0041}\u{e0042}b\u{202e}c\u{200b}d\u{1b}[2Je\r\nf\tg\u{0}";
        assert_eq!(
            message_text("p", "sent", hidden),
            "[page p sent]\nabcd[2Je\nf\tg"
        );
        let seen = "👩\u{200d}💻 ❤\u{fe0f} 日本 e\u{301}";
        assert_eq!(
            message_text("p", "sent", seen),
            format!("[page p sent]\n{seen}")
        );
    }
}
