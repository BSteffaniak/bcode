//! Making text that agents and strangers wrote harmless before it is posted.
//!
//! It notifies nobody, refers to nothing, hides nothing and loads nothing. An invisible space after
//! the sign that would do so is enough, also within code, where a sign cannot be told by its
//! surroundings with certainty.

const SPACE: char = '\u{200b}';

/// This text with at most so many characters, on its lines.
pub fn lines(text: &str, limit: usize) -> String {
    let mut safe = String::new();
    let mut at_start = true;
    let mut letters = text
        .trim()
        .chars()
        .filter(|letter| !is_hidden(*letter))
        .peekable();
    for _ in 0..limit {
        let Some(letter) = letters.next() else { break };
        // Other bots take a line such as `/merge` as an order.
        if letter == '/' && at_start {
            safe.push(SPACE);
        }
        safe.push(letter);
        let next = letters.peek().copied().unwrap_or(' ');
        let acts = match letter {
            '@' => true,
            '<' => next.is_ascii_alphabetic() || "/!?".contains(next),
            '!' => next == '[',
            '#' => next.is_ascii_digit(),
            '&' => is_entity(letters.clone()),
            '/' | '-' => next.is_ascii_digit() && is_reference(&safe),
            _ => false,
        };
        if acts {
            safe.push(SPACE);
        }
        at_start = letter == '\n' || (at_start && letter.is_whitespace());
    }
    if letters.next().is_some() {
        safe.push('…');
    }
    // What follows would be part of a block of code that does not end.
    if let Some(fence) = open_fence(&safe) {
        safe.push('\n');
        safe.push_str(&fence);
    }
    safe
}

/// Whether what follows `&` makes it stand for another sign, such as `&#64;` or `&commat;`.
fn is_entity(letters: impl Iterator<Item = char>) -> bool {
    letters
        .take(40)
        .find(|letter| !letter.is_ascii_alphanumeric() && *letter != '#')
        == Some(';')
}

/// Whether a number after this names an issue or the like, as in `GH-12` or a link to it.
fn is_reference(text: &str) -> bool {
    let text = text.as_bytes();
    ["gh-", "/issues/", "/pull/", "/pulls/", "/discussions/"]
        .iter()
        .any(|end| {
            text.len()
                .checked_sub(end.len())
                .is_some_and(|start| text[start..].eq_ignore_ascii_case(end.as_bytes()))
        })
}

/// This text on one line.
pub fn line(text: &str, limit: usize) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    lines(&words, limit).replace('\n', " ")
}

/// What a program wrote, as it is.
pub fn block(output: &str, limit: usize) -> String {
    let shown: String = output
        .replace("~~~", "~ ~ ~")
        .chars()
        .filter(|letter| !is_hidden(*letter))
        .take(limit)
        .collect();
    format!("~~~text\n{shown}\n~~~\n")
}

/// Whether this cannot be seen, or makes other text look like something else.
const fn is_hidden(letter: char) -> bool {
    (letter.is_control() && letter != '\n' && letter != '\t')
        || matches!(letter, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{e0000}'..='\u{e007f}')
}

/// The end that a block of code lacks.
fn open_fence(text: &str) -> Option<String> {
    let mut open = None;
    for line in text.lines() {
        open = fence(open.as_deref(), line);
    }
    open
}

/// The block of code that is open after this line, by its fence, if one was open before.
pub fn fence(open: Option<&str>, line: &str) -> Option<String> {
    let line = line.trim();
    if let Some(open) = open {
        return (!(line.starts_with(open) && line.chars().all(|letter| open.starts_with(letter))))
            .then(|| open.to_owned());
    }
    let sign = line.chars().next().filter(|sign| "`~".contains(*sign))?;
    let length = line.chars().take_while(|letter| *letter == sign).count();
    // Three signs and more text with another one are code within a line.
    let within = sign == '`' && line[length..].contains('`');
    (length >= 3 && !within).then(|| line[..length].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_reaches_nobody_and_hides_nothing() {
        let safe = lines(
            "Ask @octocat, see #12 and o/r#3.\n/merge\n  /bcode review\n<!-- bcode-agents --><img src=x> \
             ![a](http://x) \u{202e}abc\u{7}",
            1000,
        );
        for sign in [
            "@o", "#1", "#3", "\n/merge", " /bcode", "<!--", "<img", "![", "\u{202e}", "\u{7}",
        ] {
            assert!(!safe.contains(sign), "{sign:?} in {safe:?}");
        }
        assert_eq!(
            safe.replace(SPACE, "").lines().next(),
            Some("Ask @octocat, see #12 and o/r#3."),
            "it reads the same"
        );
        assert_eq!(lines("a < b && c != d # e", 100), "a < b && c != d # e");
        assert_eq!(lines("f(&a, &b); 1/2-3", 100), "f(&a, &b); 1/2-3");
    }

    #[test]
    fn another_way_to_write_it_does_not_act_either() {
        for (text, sign) in [
            ("&#64;octocat", "&#"),
            ("&#x40;octocat", "&#"),
            ("&commat;octocat", "&c"),
            ("Fixes &num;12", "&n"),
            ("Fixes GH-12", "GH-1"),
            ("Fixes https://github.com/o/r/issues/12", "issues/1"),
            ("https://github.com/o/r/pull/12", "pull/1"),
            ("https://github.com/o/r/Discussions/12", "Discussions/1"),
        ] {
            let safe = lines(text, 100);
            assert!(!safe.contains(sign), "{sign:?} in {safe:?}");
            assert_eq!(safe.replace(SPACE, ""), text);
        }
    }

    #[test]
    fn a_long_text_ends_and_so_does_its_code() {
        assert_eq!(lines("abcdef", 3), "abc…");
        assert_eq!(lines(&"@".repeat(50), 10).matches('@').count(), 10);
        assert_eq!(
            lines("a\n````rust\nb\n```", 100),
            "a\n````rust\nb\n```\n````"
        );
        assert_eq!(lines("```\nb\n```\nc", 100), "```\nb\n```\nc");
        assert_eq!(line("a\n\n b\n/c", 100), "a b /c");
        assert!(!block("a\n~~~\n@b", 100)[7..].starts_with("~~~"));
        assert_eq!(block("a\n~~~\nb", 100).matches("~~~").count(), 2);
    }
}
