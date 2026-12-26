//! Settings of the `workflow` executor, stored in a variant's (and optionally a case's)
//! `metadata.workflow` object. They describe an experiment, never runtime policy.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Where the prompt goes: every string equal to this placeholder in `input` and `params` is
/// replaced by the case's rendered prompt.
pub const WORKFLOW_PROMPT_PLACEHOLDER: &str = "{{prompt}}";

/// How the `workflow` executor runs one case.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowEvalConfig {
    /// The catalog name to start: a definition, a package export (`<package>/<export>`) or a
    /// plugin template such as `loop` or `goal`.
    pub definition: String,
    /// Definition files, relative to the suite file, copied into the case workspace's
    /// `.bcode/workflows` before the run starts, so `definition` can name one of them.
    /// Subdirectories of a listed directory are not copied.
    #[serde(default)]
    pub files: Vec<PathBuf>,
    /// The run input. Strings equal to [`WORKFLOW_PROMPT_PLACEHOLDER`] become the prompt.
    #[serde(default)]
    pub input: serde_json::Value,
    /// The run parameters. Strings equal to [`WORKFLOW_PROMPT_PLACEHOLDER`] become the prompt.
    #[serde(default)]
    pub params: serde_json::Value,
    /// A JSON pointer into the run output whose value says whether the run claims success,
    /// with `success_values` (default: a completed run claims success).
    #[serde(default)]
    pub success_pointer: Option<String>,
    /// Values at `success_pointer` that claim success (default `[true]`).
    #[serde(default)]
    pub success_values: Vec<serde_json::Value>,
    /// Substrings the graded answer must contain.
    ///
    /// The run output is searched as pretty-printed JSON, so quotes and newlines within its
    /// strings appear escaped.
    #[serde(default)]
    pub expected_contains: Vec<String>,
    /// A delivered file, relative to the workspace, graded instead of the run output.
    /// A missing file or one over 1 MiB is incorrect. Ignored without `expected_contains`,
    /// `expected_json` or `oracle_command`.
    #[serde(default)]
    pub answer_file: Option<PathBuf>,
    /// The exact JSON the graded answer must be.
    #[serde(default)]
    pub expected_json: Option<serde_json::Value>,
    /// A hidden check run in the workspace after the run; it passes with exit code 0 within one
    /// minute. If grading itself errors, for example on more than 1 MiB of command output, the
    /// outcome is a grader error, which is not a pass.
    /// `{{suite_dir}}` and `{{workspace}}` are replaced by the paths, unquoted. (Command judges
    /// replace only `{{suite_dir}}`.)
    #[serde(default)]
    pub oracle_command: Option<String>,
    /// A negative control: the run must complete and not claim success. One that ends otherwise,
    /// such as by a crash, was not measured. Grading then does not affect whether the case passes.
    #[serde(default)]
    pub expect_rejection: bool,
    /// Workspace files that must stay byte-identical.
    #[serde(default)]
    pub preserve_files: Vec<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::WorkflowEvalConfig;

    #[test]
    fn only_a_definition_is_required_and_unknown_fields_are_rejected() {
        let config: WorkflowEvalConfig =
            serde_json::from_value(serde_json::json!({ "definition": "loop" })).unwrap();
        assert_eq!(config.definition, "loop");
        assert!(config.input.is_null());
        assert!(
            serde_json::from_value::<WorkflowEvalConfig>(
                serde_json::json!({ "definition": "loop", "binary": "/bin/bcode" })
            )
            .is_err()
        );
    }
}
