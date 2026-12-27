//! Bounds on the nesting of source text, applied before the parser sees it.
//!
//! The parser needs twice the time for each further substitution in double quotes, and its stack
//! grows with every bracket, so limits on what it returns come too late.

use brush_parser::{ParserOptions, Token, tokenize_str_with_options};

/// Deepest nesting of `$(…)`, `` `…` ``, `$((…))`, `<(…)` and `>(…)`.
pub const MAX_SUBSTITUTIONS: usize = 12;

/// Deepest nesting of parentheses, braces, double quotes and backquotes, and of compound commands
/// without brackets.
pub const MAX_BRACKETS: usize = 100;

/// Words that a command can follow at once.
const BEFORE_COMMAND: &[&str] = &[
    "!", "[[", "if", "then", "elif", "else", "while", "until", "do", "coproc", "time",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    Substitution,
    Parenthesis,
    Brace,
    Backquote,
    DoubleQuote,
}

/// Which of the bounds `source` exceeds, as text for a message.
pub fn excess(source: &str, options: &ParserOptions) -> Option<String> {
    let (substitutions, brackets) = depths(source);
    if substitutions > MAX_SUBSTITUTIONS {
        Some(format!(
            "substitutions are nested more than {MAX_SUBSTITUTIONS} levels deep; keep results in \
             variables"
        ))
    } else if brackets > MAX_BRACKETS
        || (compound_depth(source) > MAX_BRACKETS && token_depth(source, options) > MAX_BRACKETS)
    {
        Some(format!(
            "brackets or compound commands are nested more than {MAX_BRACKETS} levels deep"
        ))
    } else {
        None
    }
}

/// The deepest nesting of substitutions, and of parentheses, braces, double quotes and backquotes.
/// Quotes that this scan and the parser read differently could hide some, so the larger of two
/// counts holds: one that follows quotes and one that ignores them.
fn depths(source: &str) -> (usize, usize) {
    let (quoted, plain) = (following_quotes(source), ignoring_quotes(source));
    (quoted.0.max(plain.0), quoted.1.max(plain.1))
}

fn ignoring_quotes(source: &str) -> (usize, usize) {
    let (mut substitutions, mut brackets) = (0_usize, 0_usize);
    let mut deepest = (0, 0);
    let mut previous = 0;
    for byte in source.bytes() {
        match byte {
            b'(' => {
                brackets += 1;
                substitutions += usize::from(matches!(previous, b'$' | b'<' | b'>'));
            }
            b'{' => brackets += 1,
            b')' => {
                brackets = brackets.saturating_sub(1);
                substitutions = substitutions.saturating_sub(1);
            }
            b'}' => brackets = brackets.saturating_sub(1),
            _ => {}
        }
        deepest = (substitutions.max(deepest.0), brackets.max(deepest.1));
        previous = byte;
    }
    deepest
}

fn following_quotes(source: &str) -> (usize, usize) {
    let bytes = source.as_bytes();
    let mut frames = Vec::new();
    let mut substitutions = 0_usize;
    let mut deepest = (0, 0);
    let mut index = 0;
    while let Some(byte) = bytes.get(index) {
        let top = frames.last().copied();
        let quoted = top == Some(Frame::DoubleQuote);
        let dollar = index > 0 && bytes[index - 1] == b'$';
        let opened = match byte {
            b'\\' => {
                index += 1;
                None
            }
            b'\'' if !quoted => {
                index += bytes[index + 1..]
                    .iter()
                    .position(|byte| *byte == b'\'')
                    .map_or(0, |length| length + 1);
                None
            }
            b'(' if dollar => Some(Frame::Substitution),
            b'(' if !quoted && index > 0 && matches!(bytes[index - 1], b'<' | b'>') => {
                Some(Frame::Substitution)
            }
            b'(' if !quoted => Some(Frame::Parenthesis),
            b'{' if dollar || !quoted => Some(Frame::Brace),
            b'"' if !quoted => Some(Frame::DoubleQuote),
            b'`' if !frames.contains(&Frame::Backquote) => Some(Frame::Backquote),
            _ => None,
        };
        let closes = match byte {
            b')' => matches!(top, Some(Frame::Substitution | Frame::Parenthesis)),
            b'}' => top == Some(Frame::Brace),
            b'"' => quoted,
            b'`' => opened.is_none(),
            _ => false,
        };
        if let Some(frame) = opened {
            substitutions += usize::from(is_substitution(frame));
            frames.push(frame);
        } else if closes {
            // A closing backquote also ends what was left open after the first one.
            while let Some(frame) = frames.pop() {
                substitutions -= usize::from(is_substitution(frame));
                if *byte != b'`' || frame == Frame::Backquote {
                    break;
                }
            }
        }
        deepest = (substitutions.max(deepest.0), frames.len().max(deepest.1));
        index += 1;
    }
    deepest
}

/// As [`compound_depth`], from the words that the parser gets. The body of a here-document or a
/// quoted text is one word there, whatever its lines start with.
fn token_depth(source: &str, options: &ParserOptions) -> usize {
    let Ok(tokens) = tokenize_str_with_options(source, &options.tokenizer_options()) else {
        return usize::MAX;
    };
    let (mut depth, mut deepest, mut negations) = (0_usize, 0, 0);
    for token in &tokens {
        let Token::Word(word, _) = token else {
            negations = 0;
            continue;
        };
        negations = if word == "!" { negations + 1 } else { 0 };
        match word.as_str() {
            "if" | "while" | "until" | "for" | "select" | "case" | "coproc" => depth += 1,
            "fi" | "done" | "esac" => depth = depth.saturating_sub(1),
            _ => {}
        }
        deepest = deepest.max(depth + negations);
    }
    deepest
}

/// The deepest nesting of `if`, loops, `case`, `coproc` and `!`, without a look at quotes.
fn compound_depth(source: &str) -> usize {
    let (mut depth, mut deepest, mut negations) = (0_usize, 0, 0);
    let mut command_follows = true;
    for part in source.split_inclusive([' ', '\t', '\n', ';', '&', '|', '(', ')', '{', '`', '"']) {
        let end = part.len() - usize::from(!part.ends_with(|last: char| last.is_alphanumeric()));
        let word = if matches!(part, "!" | "[[") {
            part
        } else {
            part.get(..end).unwrap_or(part)
        };
        if !word.is_empty() {
            if word == "!" {
                negations += 1;
            } else {
                negations = 0;
            }
            if command_follows {
                match word {
                    "if" | "while" | "until" | "for" | "select" | "case" | "coproc" => depth += 1,
                    "fi" | "done" | "esac" => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
            command_follows = BEFORE_COMMAND.contains(&word);
        }
        command_follows |= !part.ends_with([' ', '\t']) && part.len() > word.len();
        deepest = deepest.max(depth + negations);
    }
    deepest
}

const fn is_substitution(frame: Frame) -> bool {
    matches!(frame, Frame::Substitution | Frame::Backquote)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn excess(source: &str) -> Option<String> {
        super::excess(source, &crate::parser_options(false))
    }

    #[test]
    fn nesting_is_counted_in_and_outside_quotes() {
        for (source, expected) in [
            ("ls", (0, 0)),
            ("echo \"$(ls)\" \"$(ls)\"", (1, 2)),
            ("echo \"a$(echo \"b$(ls)\")\"", (2, 4)),
            ("echo $((1 + (2)))", (1, 3)),
            ("echo `ls` `ls`", (1, 1)),
            ("echo \"$(ls ')')\" \"$(echo \"$(ls)\")\"", (2, 4)),
        ] {
            assert_eq!(depths(source), expected, "{source}");
        }
        assert_eq!(excess(&"$(".repeat(MAX_SUBSTITUTIONS)), None);
        assert!(excess(&"$(".repeat(MAX_SUBSTITUTIONS + 1)).is_some());
        assert_eq!(excess(&"(".repeat(MAX_BRACKETS)), None);
        assert!(excess(&"(".repeat(MAX_BRACKETS + 1)).is_some());
        for deep in [
            "if ls; then ",
            "! ",
            "while ls\ndo ",
            "case x in a) ",
            "coproc ",
        ] {
            assert!(excess(&deep.repeat(MAX_BRACKETS + 1)).is_some(), "{deep}");
        }
        for flat in [
            "if ls; then ls; fi\n",
            "do as if ",
            "! ls; ",
            "for a in b; do ls; done;",
        ] {
            assert_eq!(excess(&flat.repeat(MAX_BRACKETS + 1)), None, "{flat}");
        }
        let body = "if x:\n    for y in z:\n".repeat(MAX_BRACKETS);
        for delimiter in ["'E'", "E"] {
            let document = format!("cat > f.py <<{delimiter}\n{body}E\n");
            assert_eq!(excess(&document), None);
            let deep = "if ls; then ".repeat(MAX_BRACKETS + 1);
            assert!(excess(&format!("{document}{deep}")).is_some());
        }
        // What only looks like a here-document hides nothing.
        let deep = "if ls; then\n".repeat(MAX_BRACKETS + 1);
        assert!(excess(&format!("ls \"<<'E'\"\n{deep}E\n")).is_some());
        assert!(excess(&format!("ls # <<'E'\n{deep}E\n")).is_some());
    }
}
