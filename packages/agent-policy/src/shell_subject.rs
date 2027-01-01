//! Borrowed policy subjects. Canonical strings are temporary, never retained per wrapper level.

use std::borrow::Cow;

use bcode_shell_command_analysis_models::{ShellCommand, ShellSourceSpan, ShellWord};

pub trait CommandWords {
    fn executable(&self) -> &ShellWord;
    fn arguments(&self) -> &[ShellWord];
}

impl CommandWords for ShellCommand {
    fn executable(&self) -> &ShellWord {
        &self.executable
    }
    fn arguments(&self) -> &[ShellWord] {
        &self.arguments
    }
}

pub struct Subject<'a> {
    pub has_assignments: bool,
    /// Whether every assignment before the command is reviewed to leave the command what it is;
    /// see [`crate::environment::is_inert`]. True without assignments. In a restriction view, this
    /// is about the assignments that the view leaves out.
    pub inert_assignments: bool,
    /// Whether this is a view of the command without its inert assignments and nothing else
    /// changed, so rules decide it exactly as they decide the command written without them.
    pub without_inert_assignments: bool,
    pub executable: Cow<'a, ShellWord>,
    pub arguments: &'a [ShellWord],
    pub source: &'a str,
    pub span: ShellSourceSpan,
    pub candidates: Vec<Cow<'a, str>>,
}

impl CommandWords for Subject<'_> {
    fn executable(&self) -> &ShellWord {
        &self.executable
    }
    fn arguments(&self) -> &[ShellWord] {
        self.arguments
    }
}

impl<'a> Subject<'a> {
    pub fn original(command: &'a ShellCommand) -> Self {
        Self {
            has_assignments: !command.assignments.is_empty(),
            inert_assignments: command.assignments.iter().all(|assignment| {
                // `NAME+=value` extends a value that is not known here.
                let extends = assignment
                    .span
                    .start
                    .checked_sub(command.span.start)
                    .and_then(|offset| command.source.get(offset as usize..))
                    .and_then(|source| source.strip_prefix(assignment.name.as_str()))
                    .is_none_or(|rest| !rest.starts_with('='));
                !extends
                    && literal(&assignment.value)
                        .is_some_and(|value| crate::environment::is_inert(&assignment.name, value))
            }),
            without_inert_assignments: false,
            executable: Cow::Borrowed(&command.executable),
            arguments: &command.arguments,
            source: &command.source,
            span: command.span,
            candidates: command
                .match_candidates
                .iter()
                .map(|candidate| Cow::Borrowed(candidate.subject.as_str()))
                .collect(),
        }
    }

    pub fn restriction(
        original: &Self,
        executable: &'a ShellWord,
        arguments: &'a [ShellWord],
        normalize: bool,
    ) -> Self {
        let executable = if normalize {
            Cow::Owned(ShellWord::Static {
                value: literal(executable)
                    .expect("validated static executable")
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
                span: executable.span(),
            })
        } else {
            Cow::Borrowed(executable)
        };
        let source = executable
            .span()
            .start
            .checked_sub(original.span.start)
            .and_then(|offset| original.source.get(offset as usize..))
            .unwrap_or(original.source);
        let mut subject = Self {
            has_assignments: false,
            inert_assignments: true,
            without_inert_assignments: false,
            executable,
            arguments,
            source,
            span: original.span,
            candidates: vec![Cow::Borrowed(source)],
        };
        subject.add_canonical();
        subject
    }

    pub fn add_candidate(&mut self, candidate: Cow<'a, str>) {
        if !self.candidates.contains(&candidate) {
            self.candidates.push(candidate);
        }
    }

    pub fn add_canonical(&mut self) {
        let words = std::iter::once(self.executable())
            .chain(self.arguments())
            .map(literal)
            .collect::<Option<Vec<_>>>();
        if let Some(words) = words
            && words
                .iter()
                .all(|word| !word.is_empty() && !word.chars().any(char::is_whitespace))
        {
            self.add_candidate(Cow::Owned(words.join(" ")));
            return;
        }
        // When the executable came from a variable (e.g. `CI=1 "$BIN" push "$arg"`), add a
        // candidate with the resolved executable name in place of its source span.
        if let Some(exec_value) = literal(self.executable())
            && !exec_value.is_empty()
            && !exec_value.chars().any(char::is_whitespace)
            && let Some(rel_start) = self.executable().span().start.checked_sub(self.span.start)
            && let Some(rel_end) = self.executable().span().end.checked_sub(self.span.start)
            && let Some(prefix) = self.source.get(..rel_start as usize)
            && let Some(suffix) = self.source.get(rel_end as usize..)
        {
            let resolved = format!("{prefix}{exec_value}{suffix}");
            if resolved != self.source {
                self.add_candidate(Cow::Owned(resolved));
            }
        }
    }
}

pub fn literal(word: &ShellWord) -> Option<&str> {
    match word {
        ShellWord::Static { value, .. } => Some(value),
        ShellWord::Dynamic { .. } => None,
    }
}

pub fn validate_executable(word: &ShellWord) -> Result<(), &'static str> {
    match literal(word) {
        None => Err(
            "which program runs is known only when it runs; write its name directly or assign it \
             to a variable in the same command",
        ),
        Some("eval" | "." | "source") => Err(
            "it runs shell source that is known only when it runs; write the commands directly \
             or source a fixed readable file before running other commands",
        ),
        Some(_) => Ok(()),
    }
}
