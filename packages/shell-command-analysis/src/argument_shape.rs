//! Parser-owned symbolic argv shapes; no expansion or environment reads occur here.

use crate::literal;
use bcode_shell_command_analysis_models::ShellArgumentShape;
use brush_parser::word::{
    Parameter, ParameterExpr, ParameterTransformOp, SpecialParameter, WordPiece,
    WordPieceWithSource,
};

pub fn shape(pieces: &[WordPieceWithSource]) -> ShellArgumentShape {
    let mut prefix = String::new();
    let mut suffix = String::new();
    let mut unknown = false;
    if !literal::has_brace_list(pieces)
        && !literal::has_pattern(pieces)
        && one(pieces, false, &mut prefix, &mut suffix, &mut unknown)
    {
        ShellArgumentShape::One { prefix, suffix }
    } else {
        pattern_prefix(pieces).map_or(ShellArgumentShape::Many, |prefix| {
            ShellArgumentShape::Paths { prefix }
        })
    }
}

/// The literal text before the first pattern or brace character of a word that expands only as
/// a pattern. Every path it matches starts with that text, up to letter case, and so does the
/// word itself, which stands when nothing matches.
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
            WordPiece::EscapeSequence(_) | WordPiece::AnsiCQuotedText(_) => {
                literal::value(std::slice::from_ref(piece), false)?
            }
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
            WordPiece::DoubleQuotedSequence(nested)
            | WordPiece::GettextDoubleQuotedSequence(nested) => {
                if !one(nested, true, prefix, suffix, unknown) {
                    return false;
                }
                continue;
            }
            WordPiece::Text(text) => Some(text.clone()),
            WordPiece::SingleQuotedText(_)
            | WordPiece::EscapeSequence(_)
            | WordPiece::AnsiCQuotedText(_) => literal::value(std::slice::from_ref(piece), quoted),
            // The shell neither splits a home directory nor takes it as a pattern.
            WordPiece::TildeExpansion(_) if is_below_home(pieces) => None,
            WordPiece::ParameterExpansion(expr) if is_number(expr) => None,
            WordPiece::ParameterExpansion(expr) if quoted && is_one_word(expr) => None,
            WordPiece::CommandSubstitution(_) | WordPiece::BackquotedCommandSubstitution(_)
                if quoted =>
            {
                None
            }
            WordPiece::ArithmeticExpression(_) => None,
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

/// Whether a word that begins with `~` names something else than the directory itself, which is
/// left unknown: it can be empty, and `~/` is another spelling of what a rule calls `~`.
fn is_below_home(pieces: &[WordPieceWithSource]) -> bool {
    pieces.iter().any(|piece| {
        matches!(&piece.piece, WordPiece::Text(text) if !text.chars().all(|c| matches!(c, '/' | '.')))
    })
}

/// Whether an expansion always gives a number, which is one word also without quotes.
const fn is_number(expr: &ParameterExpr) -> bool {
    matches!(
        expr,
        ParameterExpr::ParameterLength { .. }
            | ParameterExpr::Parameter {
                parameter: Parameter::Special(
                    SpecialParameter::PositionalParameterCount
                        | SpecialParameter::LastExitStatus
                        | SpecialParameter::ProcessId
                ),
                indirect: false,
            }
    )
}

/// Whether an expansion in double quotes always gives exactly one word.
fn is_one_word(expr: &ParameterExpr) -> bool {
    match expr {
        ParameterExpr::MemberKeys { concatenate, .. }
        | ParameterExpr::VariableNames { concatenate, .. } => *concatenate,
        _ => {
            let mut parts = Vec::new();
            parts_of(expr, true, &mut parts).is_ok()
                && parts.iter().all(|part| match part {
                    // An operand can hold `$@` or `${list[@]}`, which give several words.
                    Part::Operand(operand) => !operand.text.contains('@'),
                    Part::Arithmetic(_) | Part::Default(..) => true,
                    Part::Indirect => false,
                })
                && target(expr).is_some_and(|(parameter, _)| scalar(parameter))
        }
    }
}

const fn scalar(parameter: &Parameter) -> bool {
    !matches!(
        parameter,
        Parameter::Special(SpecialParameter::AllPositionalParameters { concatenate: false })
            | Parameter::NamedWithAllIndices {
                concatenate: false,
                ..
            }
    )
}

/// The parameter that an expansion reads, and whether it reads the one that this names.
const fn target(expr: &ParameterExpr) -> Option<(&Parameter, bool)> {
    match expr {
        ParameterExpr::Parameter {
            parameter,
            indirect,
        }
        | ParameterExpr::UseDefaultValues {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::AssignDefaultValues {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::IndicateErrorIfNullOrUnset {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::UseAlternativeValue {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::ParameterLength {
            parameter,
            indirect,
        }
        | ParameterExpr::RemoveSmallestSuffixPattern {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::RemoveLargestSuffixPattern {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::RemoveSmallestPrefixPattern {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::RemoveLargestPrefixPattern {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::Substring {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::Transform {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::UppercaseFirstChar {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::UppercasePattern {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::LowercaseFirstChar {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::LowercasePattern {
            parameter,
            indirect,
            ..
        }
        | ParameterExpr::ReplaceSubstring {
            parameter,
            indirect,
            ..
        } => Some((parameter, *indirect)),
        ParameterExpr::VariableNames { .. } | ParameterExpr::MemberKeys { .. } => None,
    }
}

/// The text of a parameter expansion that the shell expands in turn.
pub struct Operand<'a> {
    pub text: &'a str,
    /// Whether `'` and `"` in the text are plain characters or do not end the quoting around it.
    pub quoted: bool,
}

/// What the shell evaluates inside an expansion.
pub enum Part<'a> {
    Operand(Operand<'a>),
    /// A subscript, an offset, a length or an arithmetic expansion.
    Arithmetic(&'a str),
    /// The value of a variable as the name of another, which can have a subscript.
    Indirect,
    /// The value that `${name:=value}` gives a variable, whose name is not known with `${!name:=}`.
    Default(Option<&'a str>, Operand<'a>),
}

/// Collect what the shell evaluates inside the expansions of a word, whose own text is `quoted`
/// in double quotes or a here-document.
///
/// # Errors
///
/// Names an expansion that is not analyzed.
pub fn parts<'a>(
    pieces: &'a [WordPieceWithSource],
    quoted: bool,
    out: &mut Vec<Part<'a>>,
) -> Result<(), &'static str> {
    for piece in pieces {
        match &piece.piece {
            WordPiece::ParameterExpansion(expr) => parts_of(expr, quoted, out)?,
            WordPiece::ArithmeticExpression(expression) => {
                out.push(Part::Arithmetic(&expression.value));
            }
            WordPiece::DoubleQuotedSequence(nested)
            | WordPiece::GettextDoubleQuotedSequence(nested) => parts(nested, true, out)?,
            _ => {}
        }
    }
    Ok(())
}

fn parts_of<'a>(
    expr: &'a ParameterExpr,
    quoted: bool,
    out: &mut Vec<Part<'a>>,
) -> Result<(), &'static str> {
    if let Some((parameter, indirect)) = target(expr) {
        if let Parameter::NamedWithIndex { index, .. } = parameter {
            out.push(Part::Arithmetic(index));
        }
        if indirect {
            out.push(Part::Indirect);
        }
    }
    if let ParameterExpr::AssignDefaultValues {
        parameter:
            Parameter::Named(name)
            | Parameter::NamedWithIndex { name, .. }
            | Parameter::NamedWithAllIndices { name, .. },
        indirect,
        default_value,
        ..
    } = expr
    {
        let text = default_value.as_deref().unwrap_or_default();
        let name = (!indirect).then_some(name.as_str());
        out.push(Part::Default(name, Operand { text, quoted }));
    }
    // Quotes in a pattern or a replacement quote, whatever is around the expansion.
    let (operands, quoted) = match expr {
        ParameterExpr::UseDefaultValues { default_value, .. }
        | ParameterExpr::AssignDefaultValues { default_value, .. } => {
            ([default_value.as_deref(), None], quoted)
        }
        ParameterExpr::UseAlternativeValue {
            alternative_value, ..
        } => ([alternative_value.as_deref(), None], quoted),
        ParameterExpr::IndicateErrorIfNullOrUnset { error_message, .. } => {
            ([error_message.as_deref(), None], quoted)
        }
        ParameterExpr::RemoveSmallestSuffixPattern { pattern, .. }
        | ParameterExpr::RemoveLargestSuffixPattern { pattern, .. }
        | ParameterExpr::RemoveSmallestPrefixPattern { pattern, .. }
        | ParameterExpr::RemoveLargestPrefixPattern { pattern, .. }
        | ParameterExpr::UppercaseFirstChar { pattern, .. }
        | ParameterExpr::UppercasePattern { pattern, .. }
        | ParameterExpr::LowercaseFirstChar { pattern, .. }
        | ParameterExpr::LowercasePattern { pattern, .. } => ([pattern.as_deref(), None], false),
        ParameterExpr::ReplaceSubstring {
            pattern,
            replacement,
            ..
        } => ([Some(pattern.as_str()), replacement.as_deref()], false),
        ParameterExpr::Substring { offset, length, .. } => {
            out.push(Part::Arithmetic(&offset.value));
            out.extend(
                length
                    .iter()
                    .map(|length| Part::Arithmetic(length.value.as_str())),
            );
            return Ok(());
        }
        ParameterExpr::Transform {
            op: ParameterTransformOp::PromptExpand,
            ..
        } => return Err("prompt_expansion"),
        ParameterExpr::Parameter { .. }
        | ParameterExpr::ParameterLength { .. }
        | ParameterExpr::Transform { .. }
        | ParameterExpr::VariableNames { .. }
        | ParameterExpr::MemberKeys { .. } => return Ok(()),
    };
    out.extend(
        operands
            .into_iter()
            .flatten()
            .map(|text| Part::Operand(Operand { text, quoted })),
    );
    Ok(())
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
/// recognize, such as `${ command; }` or a `$` and its `(` on two lines joined by a backslash.
pub fn unrecognized_expansion(pieces: &[WordPieceWithSource]) -> bool {
    let nested = pieces.iter().any(|piece| match &piece.piece {
        WordPiece::DoubleQuotedSequence(nested)
        | WordPiece::GettextDoubleQuotedSequence(nested) => unrecognized_expansion(nested),
        _ => false,
    });
    nested
        || pieces.windows(2).any(|pair| {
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

/// Whether a word has quotes that only some shells know: `$'…'` and `$"…"`.
pub fn has_dollar_quotes(pieces: &[WordPieceWithSource]) -> bool {
    pieces.iter().any(|piece| {
        matches!(
            piece.piece,
            WordPiece::AnsiCQuotedText(_) | WordPiece::GettextDoubleQuotedSequence(_)
        )
    })
}

/// Whether the shell can only evaluate `pieces` as arithmetic, once their expansions are done.
///
/// Single quotes and backslashes are not taken, because they can hide a substitution that
/// evaluating the expression performs. With unbalanced parentheses, `$((` can begin a command
/// substitution.
pub fn is_arithmetic(pieces: &[WordPieceWithSource]) -> bool {
    let mut depth = 0_usize;
    pieces.iter().all(|piece| match &piece.piece {
        WordPiece::Text(text) => text.chars().all(|character| match character {
            '(' => {
                depth += 1;
                true
            }
            ')' => depth.checked_sub(1).map(|outer| depth = outer).is_some(),
            _ => {
                character.is_ascii_alphanumeric()
                    || character.is_ascii_whitespace()
                    || "_+-*/%<>=!&|^~?:,.#@[]\"".contains(character)
            }
        }),
        WordPiece::ParameterExpansion(_)
        | WordPiece::ArithmeticExpression(_)
        | WordPiece::CommandSubstitution(_) => true,
        _ => false,
    }) && depth == 0
}
