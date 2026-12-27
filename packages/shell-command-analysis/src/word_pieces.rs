//! Reads a word as Bash does where the word parser reads it in another way.

use brush_parser::ParserOptions;
use brush_parser::word::{self, WordPiece, WordPieceWithSource};
use std::borrow::Cow;

/// Most places of one word that are read again.
const MAX_CORRECTIONS: usize = 64;

/// Parse the text of a word. With `quoted`, it is inside double quotes or a here-document.
///
/// Two things that the parser takes for something else become command substitutions:
///
/// * `$((` whose parentheses do not match up to `))`, as in `$((command); other)`; and
/// * `<(command)` and `>(command)` in an operand such as that of `${name:-<(command)}`.
///
/// # Errors
///
/// Returns a message when:
///
/// * the word cannot be parsed; or
/// * one of the two has no end, or there are too many of them.
pub fn parse(
    text: &str,
    quoted: bool,
    options: &ParserOptions,
) -> Result<Vec<WordPieceWithSource>, String> {
    let read = |text: &str| {
        if quoted {
            word::parse_heredoc(text, options)
        } else {
            word::parse(text, options)
        }
        .map_err(|error| error.to_string())
    };
    let mut text = Cow::Borrowed(text);
    let mut pieces = read(&text)?;
    for _ in 0..MAX_CORRECTIONS {
        let Some((place, opening)) = misread(&pieces, quoted) else {
            return Ok(pieces);
        };
        let end = place + opening.source().len();
        let mut corrected = String::with_capacity(text.len() + 2);
        corrected.push_str(&text[..place]);
        corrected.push_str(opening.separator());
        let start = corrected.len();
        corrected.push_str(opening.substitution());
        corrected.push_str(&text[end..]);
        pieces = read(&corrected)?;
        if !has_substitution_at(&pieces, start) {
            return Err(format!(
                "`{}` begins a command whose end is not found",
                opening.source()
            ));
        }
        text = Cow::Owned(corrected);
    }
    Err(format!(
        "a word has more than {MAX_CORRECTIONS} process substitutions"
    ))
}

/// The beginning of a command that the parser does not see.
#[derive(Clone, Copy)]
enum Opening {
    Subshell,
    Input,
    Output,
}

impl Opening {
    const fn source(self) -> &'static str {
        match self {
            Self::Subshell => "$((",
            Self::Input => "<(",
            Self::Output => ">(",
        }
    }

    /// How the parser takes it for a command substitution.
    const fn substitution(self) -> &'static str {
        match self {
            Self::Subshell => "$( (",
            Self::Input | Self::Output => "$(",
        }
    }

    /// Empty text that keeps a `$` before it from being a part of it.
    const fn separator(self) -> &'static str {
        match self {
            Self::Subshell => "",
            Self::Input | Self::Output => "''",
        }
    }
}

/// The first place where the parser and Bash disagree.
fn misread(pieces: &[WordPieceWithSource], quoted: bool) -> Option<(usize, Opening)> {
    pieces.iter().find_map(|piece| match &piece.piece {
        // The old form `$[…]` is never a command.
        WordPiece::ArithmeticExpression(expression)
            if !is_balanced(&expression.value)
                && piece.end_index - piece.start_index == expression.value.len() + 5 =>
        {
            Some((piece.start_index, Opening::Subshell))
        }
        WordPiece::Text(text) if !quoted => [Opening::Input, Opening::Output]
            .into_iter()
            .filter_map(|opening| Some((text.find(opening.source())?, opening)))
            .min_by_key(|(place, _)| *place)
            .map(|(place, opening)| (piece.start_index + place, opening)),
        WordPiece::DoubleQuotedSequence(nested)
        | WordPiece::GettextDoubleQuotedSequence(nested) => misread(nested, true),
        _ => None,
    })
}

fn has_substitution_at(pieces: &[WordPieceWithSource], place: usize) -> bool {
    pieces.iter().any(|piece| match &piece.piece {
        WordPiece::CommandSubstitution(_) => piece.start_index == place,
        WordPiece::DoubleQuotedSequence(nested)
        | WordPiece::GettextDoubleQuotedSequence(nested) => has_substitution_at(nested, place),
        _ => false,
    })
}

/// Whether the parentheses of an expression match, without those in quotes. Bash takes the text
/// between `$((` and `))` for commands when they do not.
fn is_balanced(expression: &str) -> bool {
    matches!(scan(expression), End::Text { open: 0 })
}

/// Whether Bash takes text that begins with `((` for arithmetic, and not for two subshells: the
/// second parenthesis is closed right before another one.
pub fn is_arithmetic_command(source: &str) -> bool {
    source.strip_prefix("((").is_some_and(
        |inside| matches!(scan(inside), End::Unmatched(end) if inside[end..].starts_with("))")),
    )
}

/// How a search for matching parentheses ends.
enum End {
    /// At this `)`, which has no `(`.
    Unmatched(usize),
    /// At the end of the text, with so many `(` left.
    Text { open: usize },
}

fn scan(text: &str) -> End {
    let mut open = 0_usize;
    let mut quote = None;
    let mut characters = text.char_indices();
    while let Some((index, character)) = characters.next() {
        match (quote, character) {
            (None | Some('"'), '\\') => {
                characters.next();
            }
            (Some(closing), _) if closing == character => quote = None,
            (None, '\'' | '"') => quote = Some(character),
            (None, '(') => open += 1,
            (None, ')') if open == 0 => return End::Unmatched(index),
            (None, ')') => open -= 1,
            _ => {}
        }
    }
    End::Text { open }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command substitutions of a word, and the text around them.
    fn read(text: &str, quoted: bool) -> Result<Vec<String>, String> {
        let pieces = parse(text, quoted, &crate::parser_options(false))?;
        Ok(pieces
            .into_iter()
            .map(|piece| match piece.piece {
                WordPiece::CommandSubstitution(command) => format!("command:{command}"),
                WordPiece::Text(text) => text,
                other => format!("{other:?}"),
            })
            .collect())
    }

    #[test]
    fn arithmetic_with_unmatched_parentheses_is_a_command() {
        assert_eq!(
            read("a$((b) ; c ))", true).unwrap(),
            ["a", "command: (b) ; c ", ")"]
        );
        assert_eq!(
            read("$((b); echo ')' )", false).unwrap(),
            ["command:(b); echo ')' "]
        );
        for arithmetic in ["$((1 + (2)))", "$(((1) + (2)))", "$((\")\"))", "$[1)]"] {
            let pieces = read(arithmetic, true).unwrap();
            assert!(pieces[0].starts_with("Arithmetic"), "{pieces:?}");
        }
    }

    #[test]
    fn process_substitutions_in_text_without_quotes_are_commands() {
        let pieces = read("a <(b '}') >(c <(d))", false).unwrap();
        assert!(pieces.contains(&"command:b '}'".to_owned()), "{pieces:?}");
        assert!(pieces.contains(&"command:c <(d)".to_owned()), "{pieces:?}");
        let pieces = read("$<(b)", false).unwrap();
        assert!(pieces.contains(&"command:b".to_owned()), "{pieces:?}");
        for (text, quoted) in [("<(b)", true), ("\\<(b)", false), ("'<(b)'", false)] {
            let pieces = read(text, quoted).unwrap();
            assert!(
                pieces.iter().all(|piece| !piece.starts_with("command")),
                "{text}: {pieces:?}"
            );
        }
        assert!(read("<(b", false).is_err());
        assert!(read(&"<(b)".repeat(MAX_CORRECTIONS + 1), false).is_err());
    }

    #[test]
    fn double_parentheses_that_close_together_are_arithmetic() {
        for source in ["((1 + (2)))", "((a; b))", "(((a); b)); c)", "((')' + 1))"] {
            assert!(is_arithmetic_command(source), "{source}");
        }
        for source in ["((a) )", "((a); (b))", "( (a))", "(((a)); b)c", "((a"] {
            assert!(!is_arithmetic_command(source), "{source}");
        }
    }
}
