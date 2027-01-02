//! Restriction-only execution views derived from parsed shell words.
//!
//! These views never grant an allow: original subjects remain authoritative for
//! grants, and original spans are retained for diagnostics. Paths are compared
//! by basename only for restrictions, never as proof of executable identity.

use crate::shell_subject::{Subject, validate_executable};
use bcode_shell_command_analysis_models::ShellWord;

fn literal(word: &ShellWord) -> Option<&str> {
    match word {
        ShellWord::Static { value, .. } => Some(value),
        ShellWord::Dynamic { .. } => None,
    }
}

fn basename(value: &str) -> &str {
    value.rsplit('/').next().unwrap_or(value)
}

/// What an option of the program `time` does with the words after it.
#[derive(Clone, Copy)]
enum TimeOption {
    /// The next word is another option or the command.
    Alone,
    /// The next word is the value of the option.
    TakesNext,
    /// Nothing runs.
    Prints,
}

/// Its long options, which can be shortened as long as only one begins that way.
const TIME_OPTIONS: &[(&str, TimeOption)] = &[
    ("append", TimeOption::Alone),
    ("format", TimeOption::TakesNext),
    ("help", TimeOption::Prints),
    ("output", TimeOption::TakesNext),
    ("portability", TimeOption::Alone),
    ("quiet", TimeOption::Alone),
    ("verbose", TimeOption::Alone),
    ("version", TimeOption::Prints),
];

fn time_option(option: &str) -> Option<TimeOption> {
    if let Some(long) = option.strip_prefix("--") {
        let (name, has_value) = long
            .split_once('=')
            .map_or((long, false), |(name, _)| (name, true));
        let mut options = TIME_OPTIONS
            .iter()
            .filter(|(option, _)| option.starts_with(name));
        return match (options.next()?.1, options.next(), has_value) {
            (TimeOption::TakesNext, None, true) => Some(TimeOption::Alone),
            (kind, None, false) => Some(kind),
            _ => None,
        };
    }
    for (index, letter) in option.char_indices().skip(1) {
        match letter {
            'a' | 'p' | 'q' | 'v' => {}
            // The rest of the word is the value, if there is one.
            'f' | 'o' if index + 1 < option.len() => return Some(TimeOption::Alone),
            'f' | 'o' => return Some(TimeOption::TakesNext),
            'V' => return Some(TimeOption::Prints),
            _ => return None,
        }
    }
    Some(TimeOption::Alone)
}

/// Resolve only reviewed launcher syntax. Unknown/dynamic launcher options must
/// not turn a configured denial into an allow. Also tells whether all assignments of the
/// launcher are inert.
fn launched_word(
    executable: &str,
    arguments: &[ShellWord],
) -> Result<Option<(usize, bool)>, String> {
    if executable == "env" {
        let utility = crate::environment::utility(arguments).map_err(str::to_owned)?;
        let index = utility.executable_index;
        return Ok((index < arguments.len()).then_some((index, utility.inert_assignments)));
    }
    let mut index = 0;
    while let Some(word) = arguments.get(index) {
        let value = literal(word).ok_or(
            "a launcher argument is known only when it runs; write the launcher options and \
             program name as fixed words, or put `--` before dynamic arguments",
        )?;
        if value == "--" {
            index += 1;
            break;
        }
        match executable {
            "command" => {
                if matches!(value, "-v" | "-V") {
                    return Ok(None); // Query only: it does not execute its operand.
                }
                if value == "-p" {
                    index += 1;
                    continue;
                }
                if value.starts_with('-') {
                    return Err(
                        "unsupported `command` launcher option; use `command -p`, `command --`, \
                         or run the program directly"
                            .to_owned(),
                    );
                }
            }
            "exec" => {
                if matches!(value, "-c" | "-l" | "-cl" | "-lc") {
                    index += 1;
                    continue;
                }
                if value == "-a" {
                    index += 1;
                    if arguments.get(index).and_then(literal).is_none() {
                        return Err(
                            "missing or dynamic `exec -a` name; give `-a` a fixed name or omit it"
                                .to_owned(),
                        );
                    }
                    index += 1;
                    continue;
                }
                if value.starts_with('-') {
                    return Err(
                        "unsupported `exec` launcher option; use `-c`, `-l`, `-a NAME`, or `--`, \
                         or run the program directly"
                            .to_owned(),
                    );
                }
            }
            // Not the keyword, which the analysis reads, but the program or a quoted word.
            "time" => {
                if value.len() > 1 && value.starts_with('-') {
                    index += 1;
                    match time_option(value).ok_or(
                        "unsupported `time` launcher option; use standard `time` options or run \
                         the command directly",
                    )? {
                        TimeOption::Alone => {}
                        TimeOption::Prints => return Ok(None),
                        TimeOption::TakesNext => {
                            if arguments.get(index).and_then(literal).is_none() {
                                return Err(
                                    "`time` option requires a static value; pass a fixed value \
                                     or run the command directly"
                                        .to_owned(),
                                );
                            }
                            index += 1;
                        }
                    }
                    continue;
                }
            }
            "builtin" => {}
            _ => return Ok(None),
        }
        break;
    }
    Ok((index < arguments.len()).then_some((index, true)))
}

// A work allowance, not a wrapper-depth limit. Source/argv scans across all
// views are charged before allocating canonical candidates or matching rules.
const MAX_VIEW_WORK: usize = 1024 * 1024;

struct ViewWork(usize);

impl ViewWork {
    fn charge(
        &mut self,
        subject: &Subject<'_>,
        executable: &ShellWord,
        arguments: &[ShellWord],
    ) -> Result<(), String> {
        let offset = executable.span().start.saturating_sub(subject.span.start) as usize;
        let work = subject
            .source
            .len()
            .saturating_sub(offset)
            .saturating_add(arguments.len());
        self.0 = self.0.checked_sub(work).ok_or(
            "shell execution views exceed work allowance; simplify nested wrappers or split into \
             separate commands",
        )?;
        Ok(())
    }
}

/// Visit one borrowed view at a time. No suffix commands survive the callback.
pub fn visit(subject: &Subject<'_>, mut visitor: impl FnMut(&Subject<'_>)) -> Result<(), String> {
    let mut executable = subject.executable.as_ref();
    let mut arguments = subject.arguments;
    let mut first = true;
    let mut inert_assignments = subject.inert_assignments;
    let mut work = ViewWork(MAX_VIEW_WORK);
    loop {
        validate_executable(executable).map_err(str::to_owned)?;
        let value = literal(executable).expect("validated executable");
        let name = basename(value);
        if name != value || (first && subject.has_assignments) {
            work.charge(subject, executable, arguments)?;
            let mut view = Subject::restriction(subject, executable, arguments, name != value);
            view.inert_assignments = inert_assignments;
            view.without_inert_assignments =
                first && subject.has_assignments && subject.inert_assignments && name == value;
            validate_executable(&view.executable).map_err(str::to_owned)?;
            visitor(&view);
        }
        first = false;
        if !matches!(name, "env" | "command" | "exec" | "builtin" | "time") {
            break;
        }
        let Some((index, launcher_is_inert)) = launched_word(name, arguments)? else {
            break;
        };
        inert_assignments &= launcher_is_inert;
        executable = &arguments[index];
        arguments = &arguments[index + 1..];
        validate_executable(executable).map_err(str::to_owned)?;
        work.charge(subject, executable, arguments)?;
        let mut view = Subject::restriction(subject, executable, arguments, false);
        view.inert_assignments = inert_assignments;
        visitor(&view);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_shell_command_analysis::analyze;
    use bcode_shell_command_analysis_models::ShellAnalysisRequest;

    #[test]
    fn restriction_views_borrow_original_argv_and_source() {
        let analysis = analyze(&ShellAnalysisRequest::posix(
            "MODE=test command env -i /usr/bin/git status",
        ))
        .unwrap();
        let command = &analysis.commands[0];
        let subject = crate::environment::effective_command(command).unwrap();
        let mut visits = 0;
        visit(&subject, |view| {
            visits += 1;
            let end = command.arguments.as_ptr_range().end;
            assert_eq!(view.arguments.as_ptr_range().end, end);
            assert_eq!(
                view.source.as_bytes().as_ptr_range().end,
                command.source.as_bytes().as_ptr_range().end
            );
        })
        .unwrap();
        assert_eq!(visits, 4);
    }
}
