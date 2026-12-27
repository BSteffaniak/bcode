//! What the shell makes of the literal text in a word.

use brush_parser::word::{WordPiece, WordPieceWithSource};

/// Stands for the unknown value of an expansion in rendered text.
pub const EXPANSION: char = '\0';

/// Beginnings of brace lists that are looked at in one word. A word with more counts as a list.
const MAX_BRACES: usize = 64;

/// Longest array subscript, in characters, that is searched for a substitution.
const MAX_SUBSCRIPT: usize = 1024;

/// The exact value of a word without expansions, or `None`. With `quoted`, the text is inside
/// double quotes or a here-document.
pub fn value(pieces: &[WordPieceWithSource], quoted: bool) -> Option<String> {
    if !quoted && (has_pattern(pieces) || has_brace_list(pieces)) {
        return None;
    }
    let mut value = String::new();
    for piece in pieces {
        match &piece.piece {
            WordPiece::Text(text) if quoted => value.push_str(&text.replace("\\\n", "")),
            WordPiece::Text(text) | WordPiece::SingleQuotedText(text) => value.push_str(text),
            WordPiece::EscapeSequence(text) => value.push_str(escaped(text)),
            WordPiece::AnsiCQuotedText(text) => value.push_str(&ansi_c(text)?),
            WordPiece::DoubleQuotedSequence(nested)
            | WordPiece::GettextDoubleQuotedSequence(nested) => {
                value.push_str(&self::value(nested, true)?);
            }
            _ => return None,
        }
    }
    Some(value)
}

/// What a backslash and the character after it stand for.
fn escaped(sequence: &str) -> &str {
    match sequence.strip_prefix('\\') {
        Some("\n") => "",
        Some(character) => character,
        None => sequence,
    }
}

/// Whether unquoted text of a word can match file names: `*`, `?` or a closed `[…]`.
pub fn has_pattern(pieces: &[WordPieceWithSource]) -> bool {
    let mut open = false;
    pieces.iter().any(|piece| match &piece.piece {
        WordPiece::Text(text) => text.chars().any(|character| {
            open |= character == '[';
            matches!(character, '*' | '?') || (open && character == ']')
        }),
        _ => false,
    })
}

/// Whether the shell makes several words of `{a,b}` or `{1..3}` in this word. `{}`, `HEAD@{1}`
/// and `{{.Name}}` stay as they are.
pub fn has_brace_list(pieces: &[WordPieceWithSource]) -> bool {
    let mut text = Vec::new();
    for piece in pieces {
        match &piece.piece {
            WordPiece::Text(unquoted) => text.extend(unquoted.bytes()),
            _ => text.push(0),
        }
    }
    let mut lists = text
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'{')
        .map(|(index, _)| &text[index + 1..]);
    lists.by_ref().take(MAX_BRACES).any(is_brace_list) || lists.next().is_some()
}

/// Whether the text after a `{` reaches its `}` with a separator in between.
fn is_brace_list(text: &[u8]) -> bool {
    let mut depth = 0_usize;
    let mut separated = false;
    for (index, byte) in text.iter().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' if depth > 0 => depth -= 1,
            b'}' if separated => return true,
            b',' if depth == 0 => separated = true,
            b'.' if depth == 0 && text.get(index + 1) == Some(&b'.') => separated = true,
            _ => {}
        }
    }
    false
}

/// Decode the text between the quotes of `$'…'`. `None` means a value that is no text, or that
/// ends at a NUL.
pub fn ansi_c(text: &str) -> Option<String> {
    let bytes = ansi_c_bytes(text).filter(|bytes| !bytes.contains(&0))?;
    String::from_utf8(bytes).ok()
}

/// The bytes that `$'…'` stands for, or `None` when that depends on the version of the shell.
fn ansi_c_bytes(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    let push = |bytes: &mut Vec<u8>, character: char| {
        bytes.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
    };
    while let Some(character) = characters.next() {
        if character != '\\' {
            push(&mut bytes, character);
            continue;
        }
        let Some(escape) = characters.next() else {
            bytes.push(b'\\');
            break;
        };
        let mut digits = |radix: u32, maximum: usize, first: Option<u32>| {
            let mut value = first;
            for _ in usize::from(first.is_some())..maximum {
                let Some(digit) = characters.peek().and_then(|next| next.to_digit(radix)) else {
                    break;
                };
                characters.next();
                value = Some(value.unwrap_or(0) * radix + digit);
            }
            value
        };
        match escape {
            'a' => bytes.push(0x07),
            'b' => bytes.push(0x08),
            'e' | 'E' => bytes.push(0x1b),
            'f' => bytes.push(0x0c),
            'n' => bytes.push(b'\n'),
            'r' => bytes.push(b'\r'),
            't' => bytes.push(b'\t'),
            'v' => bytes.push(0x0b),
            '\\' | '\'' | '"' | '?' => push(&mut bytes, escape),
            '0'..='7' => {
                let value = digits(8, 3, escape.to_digit(8))?;
                bytes.push(u8::try_from(value & 0xff).ok()?);
            }
            'x' => bytes.push(u8::try_from(digits(16, 2, None)?).ok()?),
            'u' => push(&mut bytes, char::from_u32(digits(16, 4, None)?)?),
            'U' => push(&mut bytes, char::from_u32(digits(16, 8, None)?)?),
            // The rules for control characters differ between versions of the shell.
            'c' => return None,
            other => {
                bytes.push(b'\\');
                push(&mut bytes, other);
            }
        }
    }
    Some(bytes)
}

/// Whether a word has a `$'…'` that cannot be decoded and can hold something that a shell expands.
pub fn has_hidden_expansion(pieces: &[WordPieceWithSource]) -> bool {
    pieces.iter().any(|piece| match &piece.piece {
        WordPiece::AnsiCQuotedText(text) => {
            ansi_c(text).is_none()
                && ansi_c_bytes(text)
                    .is_none_or(|bytes| bytes.iter().any(|byte| matches!(byte, b'$' | b'`' | b'[')))
        }
        WordPiece::DoubleQuotedSequence(nested)
        | WordPiece::GettextDoubleQuotedSequence(nested) => has_hidden_expansion(nested),
        _ => false,
    })
}

/// The text of a word as a program receives it, with a mark in place of each expansion and of what
/// cannot be decoded.
pub fn rendered(pieces: &[WordPieceWithSource]) -> String {
    let mut text = String::new();
    for piece in pieces {
        match &piece.piece {
            WordPiece::Text(literal) | WordPiece::SingleQuotedText(literal) => {
                text.push_str(literal);
            }
            WordPiece::EscapeSequence(literal) => text.push_str(escaped(literal)),
            WordPiece::AnsiCQuotedText(literal) => {
                text.push_str(&ansi_c(literal).unwrap_or_else(|| EXPANSION.to_string()));
            }
            WordPiece::DoubleQuotedSequence(nested)
            | WordPiece::GettextDoubleQuotedSequence(nested) => text.push_str(&rendered(nested)),
            _ => text.push(EXPANSION),
        }
    }
    text
}

/// Whether text that the shell does not expand here holds a substitution.
pub fn has_substitution(text: &str) -> bool {
    text.match_indices(['$', '`'])
        .any(|(index, _)| starts_substitution(&text[index..]))
}

/// Text of a program that runs a command when arithmetic reads it from a variable.
#[derive(Default)]
pub struct EvaluableText {
    /// Some text is a subscript with a substitution.
    complete: bool,
    /// Some text has a substitution, and
    substitution: bool,
    /// some text has a subscript that another one can fill.
    open_subscript: bool,
}

impl EvaluableText {
    pub fn add(&mut self, text: &str) {
        self.complete |= has_subscript_with_substitution(text);
        self.substitution |= has_substitution(text);
        self.open_subscript |= has_open_subscript(text);
    }

    pub const fn append(&mut self, other: &Self) {
        self.complete |= other.complete;
        self.substitution |= other.substitution;
        self.open_subscript |= other.open_subscript;
    }

    pub const fn runs_commands(&self) -> bool {
        self.complete || (self.substitution && self.open_subscript)
    }
}

/// Whether text has a subscript with an expansion in it or without an end, as `name[$other]` and
/// `name[`.
fn has_open_subscript(text: &str) -> bool {
    text.match_indices('[').any(|(start, _)| {
        follows_name(&text[..start])
            && text[start + 1..]
                .chars()
                .take(MAX_SUBSCRIPT)
                .take_while(|character| *character != ']')
                .any(|character| character == EXPANSION)
            || (follows_name(&text[..start]) && !text[start + 1..].contains(']'))
    })
}

/// Whether the text before a `[` can end in the name of an array.
fn follows_name(text: &str) -> bool {
    text.chars()
        .next_back()
        .is_some_and(|name| name == '_' || name == EXPANSION || name.is_ascii_alphanumeric())
}

/// Whether text that the shell does not expand here holds an array subscript with a substitution,
/// such as `name[$(command)]`. Arithmetic that reads the text from a variable runs the command.
/// At the beginning, the name can come from another text.
fn has_subscript_with_substitution(text: &str) -> bool {
    text.match_indices('[').any(|(start, _)| {
        (start == 0 || follows_name(&text[..start]))
            && subscript_has_substitution(&text[start + 1..])
    })
}

fn subscript_has_substitution(text: &str) -> bool {
    let mut depth = 0_usize;
    for (count, (index, character)) in text.char_indices().enumerate() {
        match character {
            // Not looked at further, so it can hold one.
            _ if count >= MAX_SUBSCRIPT => return true,
            '[' => depth += 1,
            ']' if depth == 0 => return false,
            ']' => depth -= 1,
            '$' | '`' if starts_substitution(&text[index..]) => return true,
            _ => {}
        }
    }
    false
}

fn starts_substitution(text: &str) -> bool {
    text.starts_with('`')
        || (text.starts_with("$(") && !text.starts_with("$(("))
        || ["${ ", "${\t", "${\n", "${|"]
            .iter()
            .any(|start| text.starts_with(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_of_ansi_c_quotes_are_decoded() {
        for (text, expected) in [
            ("push", Some("push")),
            (r"a\tb\n", Some("a\tb\n")),
            (r"\x70\165\u0073\U00000068", Some("push")),
            (r"it\'s \\ \q", Some(r"it's \ \q")),
            (r"\303\251", Some("é")),
            (r"\xff", None),
            (r"a\0b", None),
            (r"\ca", None),
        ] {
            assert_eq!(ansi_c(text).as_deref(), expected, "{text}");
        }
    }

    #[test]
    fn substitutions_in_subscripts_are_found_in_text() {
        for text in [
            "a[$(ls)]",
            "x a[b[1] + `ls`]",
            "a[${ ls; }]",
            "\0[$(ls)]",
            "[$(ls)]",
        ] {
            assert!(has_subscript_with_substitution(text), "{text}");
        }
        for text in [
            "at [$(date)] start",
            "a[1] $(ls)",
            "a[$((1))]",
            "a[$i]",
            "use list[i] and `ls`",
        ] {
            assert!(!has_subscript_with_substitution(text), "{text}");
        }
    }

    #[test]
    fn a_subscript_can_be_put_together_from_several_texts() {
        for texts in [&["a[", "$(ls)", "]"][..], &["`ls`", "x a[1 + \0]"]] {
            let mut evaluable = EvaluableText::default();
            for text in texts {
                evaluable.add(text);
            }
            assert!(evaluable.runs_commands(), "{texts:?}");
        }
        for texts in [&["a[1]", "$(ls)"][..], &["a[\0]", "ls"], &["[a", "$(ls)"]] {
            let mut evaluable = EvaluableText::default();
            for text in texts {
                evaluable.add(text);
            }
            assert!(!evaluable.runs_commands(), "{texts:?}");
        }
    }
}
