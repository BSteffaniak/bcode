//! Parser-owned symbolic argv shapes; no expansion or environment reads occur here.

use bcode_shell_command_analysis_models::ShellArgumentShape;
use brush_parser::word::{
    Parameter, ParameterExpr, SpecialParameter, WordPiece, WordPieceWithSource,
};

pub fn shape(pieces: &[WordPieceWithSource]) -> ShellArgumentShape {
    let mut prefix = String::new();
    let mut suffix = String::new();
    let mut unknown = false;
    if one(pieces, false, &mut prefix, &mut suffix, &mut unknown) {
        ShellArgumentShape::One { prefix, suffix }
    } else {
        pattern_prefix(pieces).map_or(ShellArgumentShape::Many, |prefix| {
            ShellArgumentShape::Paths { prefix }
        })
    }
}

/// The literal text before the first pattern or brace character of a word that expands only as
/// a pattern. Every path it matches starts with that text, and so does the word itself, which
/// stands when nothing matches.
fn pattern_prefix(pieces: &[WordPieceWithSource]) -> Option<String> {
    let mut prefix = String::new();
    let mut pattern = false;
    for piece in pieces {
        let text = match &piece.piece {
            WordPiece::Text(text) => {
                let literal = text.find(['*', '?', '[', '{']);
                if !pattern {
                    prefix.push_str(&text[..literal.unwrap_or(text.len())]);
                }
                pattern |= literal.is_some();
                continue;
            }
            WordPiece::SingleQuotedText(text) => text.clone(),
            WordPiece::EscapeSequence(text) => brush_parser::unquote_str(text),
            WordPiece::DoubleQuotedSequence(nested) => {
                let (mut text, mut suffix, mut unknown) = (String::new(), String::new(), false);
                if !one(nested, true, &mut text, &mut suffix, &mut unknown) || unknown {
                    return None;
                }
                text
            }
            _ => return None,
        };
        if !pattern {
            prefix.push_str(&text);
        }
    }
    (pattern && !prefix.is_empty() && !prefix.starts_with('~')).then_some(prefix)
}

fn one(
    pieces: &[WordPieceWithSource],
    quoted: bool,
    prefix: &mut String,
    suffix: &mut String,
    unknown: &mut bool,
) -> bool {
    for piece in pieces {
        let text = match &piece.piece {
            WordPiece::Text(text) if quoted || !text.contains(['*', '?', '[']) => {
                Some(text.clone())
            }
            WordPiece::SingleQuotedText(text) => Some(text.clone()),
            WordPiece::EscapeSequence(text) => Some(brush_parser::unquote_str(text)),
            WordPiece::DoubleQuotedSequence(nested) => {
                if !one(nested, true, prefix, suffix, unknown) {
                    return false;
                }
                continue;
            }
            WordPiece::ParameterExpansion(ParameterExpr::Parameter {
                parameter,
                indirect: false,
            }) if quoted && scalar(parameter) => None,
            WordPiece::CommandSubstitution(_) | WordPiece::BackquotedCommandSubstitution(_)
                if quoted =>
            {
                None
            }
            _ => return false,
        };
        if let Some(text) = text {
            if *unknown {
                suffix.push_str(&text);
            } else {
                prefix.push_str(&text);
            }
        } else {
            *unknown = true;
            suffix.clear();
        }
    }
    true
}

const fn scalar(parameter: &Parameter) -> bool {
    matches!(
        parameter,
        Parameter::Named(_)
            | Parameter::Positional(_)
            | Parameter::Special(
                SpecialParameter::PositionalParameterCount
                    | SpecialParameter::LastExitStatus
                    | SpecialParameter::CurrentOptionFlags
                    | SpecialParameter::ProcessId
                    | SpecialParameter::LastBackgroundProcessId
                    | SpecialParameter::ShellName
                    | SpecialParameter::AllPositionalParameters { concatenate: true }
            )
    )
}

/// Return the recursively expandable operand of supported POSIX scalar parameter operators.
/// Errors mean unsupported syntax or a plain parameter such as `$name`; `Ok(None)` means
/// no operand.
pub fn parameter_operand(expr: &ParameterExpr) -> Result<Option<&str>, ()> {
    let (parameter, operand) = match expr {
        ParameterExpr::UseDefaultValues {
            parameter,
            indirect: false,
            default_value,
            ..
        }
        | ParameterExpr::AssignDefaultValues {
            parameter,
            indirect: false,
            default_value,
            ..
        } => (parameter, default_value.as_deref()),
        ParameterExpr::UseAlternativeValue {
            parameter,
            indirect: false,
            alternative_value,
            ..
        } => (parameter, alternative_value.as_deref()),
        ParameterExpr::IndicateErrorIfNullOrUnset {
            parameter,
            indirect: false,
            error_message,
            ..
        } => (parameter, error_message.as_deref()),
        ParameterExpr::RemoveSmallestSuffixPattern {
            parameter,
            indirect: false,
            pattern,
        }
        | ParameterExpr::RemoveLargestSuffixPattern {
            parameter,
            indirect: false,
            pattern,
        }
        | ParameterExpr::RemoveSmallestPrefixPattern {
            parameter,
            indirect: false,
            pattern,
        }
        | ParameterExpr::RemoveLargestPrefixPattern {
            parameter,
            indirect: false,
            pattern,
        } => (parameter, pattern.as_deref()),
        ParameterExpr::ParameterLength {
            parameter,
            indirect: false,
        } => (parameter, None),
        _ => return Err(()),
    };
    scalar(parameter).then_some(operand).ok_or(())
}

/// The text of a parameter expansion that the shell expands in turn.
pub struct Operand<'a> {
    pub text: &'a str,
    /// Whether `'` and `"` in the text are plain characters or do not end the quoting around it.
    pub quoted: bool,
}

/// Collect the operands in a word, whose own text is `quoted` in double quotes or a
/// here-document.
pub fn operands<'a>(pieces: &'a [WordPieceWithSource], quoted: bool, out: &mut Vec<Operand<'a>>) {
    for piece in pieces {
        match &piece.piece {
            WordPiece::ParameterExpansion(expr) => {
                if let Ok(Some(text)) = parameter_operand(expr) {
                    // Quotes in a pattern quote, whatever is around the expansion.
                    let quoted = quoted && !removes_pattern(expr);
                    out.push(Operand { text, quoted });
                }
            }
            WordPiece::DoubleQuotedSequence(nested)
            | WordPiece::GettextDoubleQuotedSequence(nested) => operands(nested, true, out),
            _ => {}
        }
    }
}

const fn removes_pattern(expr: &ParameterExpr) -> bool {
    matches!(
        expr,
        ParameterExpr::RemoveSmallestSuffixPattern { .. }
            | ParameterExpr::RemoveLargestSuffixPattern { .. }
            | ParameterExpr::RemoveSmallestPrefixPattern { .. }
            | ParameterExpr::RemoveLargestPrefixPattern { .. }
    )
}

/// Whether the parser and the shell can disagree on where a quoted operand ends. The parser
/// takes `'` as a quote there and skips what it encloses; the shell can read a `}` or `"` in it.
pub fn uncertain_end(pieces: &[WordPieceWithSource]) -> bool {
    let has = |wanted: &[char]| {
        pieces.iter().any(|piece| match &piece.piece {
            WordPiece::Text(text) => text.contains(wanted),
            _ => false,
        })
    };
    has(&['\'']) && has(&['}', '"'])
}

/// Whether a `$` stands before text that begins an expansion which the parser did not
/// recognize, such as `${name@P}` or a `$` and its `(` on two lines joined by a backslash.
fn unrecognized_expansion(pieces: &[WordPieceWithSource]) -> bool {
    pieces.windows(2).any(|pair| {
        matches!(&pair[0].piece, WordPiece::Text(text) if text.ends_with('$'))
            && match &pair[1].piece {
                WordPiece::Text(text) => {
                    text.starts_with(['{', '(', '[']) || text.starts_with("\\\n")
                }
                WordPiece::EscapeSequence(text) => text == "\\\n",
                _ => false,
            }
    })
}

/// Complex parameter/arithmetic expansions can contain executable source. Until recursively
/// analyzed, report them as unsupported rather than granting broad-policy authorization.
pub fn unsupported(pieces: &[WordPieceWithSource]) -> bool {
    if unrecognized_expansion(pieces) {
        return true;
    }
    pieces.iter().any(|piece| match &piece.piece {
        WordPiece::ParameterExpansion(ParameterExpr::Parameter {
            parameter,
            indirect: false,
        }) => {
            !scalar(parameter)
                && !matches!(
                    parameter,
                    Parameter::Special(SpecialParameter::AllPositionalParameters { .. })
                )
        }
        WordPiece::ParameterExpansion(expr) if parameter_operand(expr).is_ok() => false,
        WordPiece::ParameterExpansion(_) | WordPiece::ArithmeticExpression(_) => true,
        WordPiece::DoubleQuotedSequence(nested)
        | WordPiece::GettextDoubleQuotedSequence(nested) => unsupported(nested),
        _ => false,
    })
}
