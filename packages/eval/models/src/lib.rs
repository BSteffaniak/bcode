#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Serializable schema types for Bcode eval suites, runs, and reports.

mod outcome;
mod workflow;
pub use outcome::{EvalOutcome, EvalOutcomeCounts, EvalPlannedRepetition};
pub use workflow::{WORKFLOW_PROMPT_PLACEHOLDER, WorkflowEvalConfig};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Current eval improvement campaign schema version.
pub const CURRENT_IMPROVEMENT_SCHEMA_VERSION: u32 = 1;

/// Current eval suite schema version.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Named eval suite containing cases, variants, judges, and run defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalSuite {
    /// Suite schema version.
    pub schema_version: u32,
    /// Stable suite id used in artifact paths and baselines.
    pub id: String,
    /// Human-readable suite name.
    pub name: String,
    /// Optional suite description.
    #[serde(default)]
    pub description: Option<String>,
    /// Run defaults.
    #[serde(default)]
    pub run: EvalRunConfig,
    /// Environment capture settings.
    #[serde(default)]
    pub environment: EvalEnvironmentConfig,
    /// Score aggregation weights.
    #[serde(default)]
    pub score: EvalScoreConfig,
    /// Regression threshold configuration.
    #[serde(default)]
    pub regression: EvalRegressionConfig,
    /// Arbitrary suite metadata.
    ///
    /// The runner reads these keys:
    ///
    /// * `paired_schedule_seed`: unsigned integer that selects seeded, interleaved execution.
    /// * `require_paired_quality`: boolean that makes the paired quality report gate the run. The
    ///   report compares agent variants with the one whose id is `single`; without that baseline, or
    ///   with a variant of another executor, the run never passes.
    /// * `pricing` or `report.pricing`: table from model to `input_per_million`,
    ///   `output_per_million`, and optional `cached_input_per_million` prices for reports. Entries
    ///   with a missing or invalid rate are ignored.
    ///
    /// The runner sets `suite_dir` to the suite's directory, replacing any declared value.
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// Variant definitions.
    #[serde(default)]
    pub variants: Vec<EvalVariant>,
    /// Case definitions.
    #[serde(default)]
    pub cases: Vec<EvalCase>,
    /// Cross-variant measurement comparisons evaluated within one run.
    #[serde(default)]
    pub comparisons: Vec<EvalComparisonCriterion>,
}

/// Follow-up turn configuration for agent variants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalFollowUpConfig {
    /// Prompt sent on the same session after the main turn completes.
    pub prompt: String,
    /// Stop and restart the isolated daemon before sending the follow-up.
    ///
    /// Exercises session resume: the follow-up must reconnect through normal application
    /// boundaries and continue the same canonical session.
    #[serde(default)]
    pub restart_daemon: bool,
}

/// One cross-variant measurement comparison evaluated within a run.
///
/// The `variant` measurement is divided by the `baseline_variant` measurement (both averaged
/// across repetitions and cases). Exactly one of `max_ratio` or `min_ratio` must be set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalComparisonCriterion {
    /// Stable criterion id used in diagnostics.
    pub id: String,
    /// Measurement key compared between variants.
    pub metric: String,
    /// Variant whose measurement is the numerator.
    pub variant: String,
    /// Variant whose measurement is the denominator.
    pub baseline_variant: String,
    /// Inclusive maximum allowed `variant / baseline_variant` ratio.
    #[serde(default)]
    pub max_ratio: Option<f64>,
    /// Inclusive minimum allowed `variant / baseline_variant` ratio.
    #[serde(default)]
    pub min_ratio: Option<f64>,
    /// Whether a failed comparison fails the run.
    #[serde(default = "default_true")]
    pub required: bool,
}

/// Outcome of one cross-variant comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalComparisonResult {
    /// Criterion id.
    pub id: String,
    /// Measurement key compared.
    pub metric: String,
    /// Numerator variant.
    pub variant: String,
    /// Denominator variant.
    pub baseline_variant: String,
    /// Numerator measurement, when present.
    #[serde(default)]
    pub variant_value: Option<f64>,
    /// Denominator measurement, when present.
    #[serde(default)]
    pub baseline_value: Option<f64>,
    /// Observed ratio, when both values were present and the baseline was non-zero.
    #[serde(default)]
    pub ratio: Option<f64>,
    /// Whether the criterion held. False also when a value was missing; see `outcome`.
    pub passed: bool,
    /// What it came to. Absent in results written before outcomes were recorded; use
    /// `effective_outcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<EvalOutcome>,
    /// Whether this criterion was required.
    pub required: bool,
    /// Human-readable explanation.
    pub detail: String,
}

/// Run defaults for a suite or invocation.
///
/// A declared table must set every field except `timeout_mode` and `max_duration_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalRunConfig {
    /// Repetitions per case/variant pair.
    pub repetitions: u32,
    /// Per-repetition wall-clock limit, or idle interval under explicit idle mode.
    ///
    /// An agent follow-up turn gets its own limit. Direct tool and replay variants do not
    /// enforce it.
    pub timeout_ms: u64,
    /// Interpretation of `timeout_ms`; omitted modes retain legacy wall-clock behavior.
    #[serde(default)]
    pub timeout_mode: EvalTimeoutMode,
    /// Optional independent total execution limit in milliseconds.
    ///
    /// Only command and agent variants enforce it; agent variants apply it to each turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_ms: Option<u64>,
    /// Workspace isolation strategy.
    pub isolation: EvalIsolation,
    /// Shuffle case order within each repetition round.
    ///
    /// Applies only when suite metadata sets `paired_schedule_seed`, which seeds the shuffle.
    pub randomize_case_order: bool,
    /// Stop early after a failed repetition.
    ///
    /// Skips the current variant's remaining repetitions and cases, then continues with the next
    /// variant. Under `paired_schedule_seed`, it stops the whole schedule instead.
    pub fail_fast: bool,
}

impl Default for EvalRunConfig {
    fn default() -> Self {
        Self {
            repetitions: 1,
            timeout_ms: 60_000,
            timeout_mode: EvalTimeoutMode::WallClock,
            max_duration_ms: None,
            isolation: EvalIsolation::TempCopy,
            randomize_case_order: false,
            fail_fast: false,
        }
    }
}

/// Interpretation of an eval execution timeout.
///
/// This is opt-in: historical `timeout_ms` values remain wall-clock limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalTimeoutMode {
    /// Bound total execution elapsed time by `timeout_ms`.
    #[default]
    WallClock,
    /// Bound inactivity by `timeout_ms`, resetting only on substantive progress.
    ///
    /// Model, tool, and stage progress includes descendants. Polling, heartbeats,
    /// and merely observing a running state do not reset the interval.
    ///
    /// Only agent variants support this mode. When it is selected, commands do not run and their
    /// repetitions come to [`EvalOutcome::NotMeasured`], and workflow variants treat `timeout_ms`
    /// as a wall-clock limit.
    Idle,
}

/// Effective timeout settings retained with newly observed execution results.
///
/// Execution adapters validate positive durations and own runtime scheduling
/// and progress observation; resolution alone does not validate these settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalResolvedTimeout {
    /// Interpretation of `timeout_ms`.
    pub timeout_mode: EvalTimeoutMode,
    /// Wall-clock limit or idle interval in milliseconds; must be validated positive.
    pub timeout_ms: u64,
    /// Optional total execution limit, independent of idle resets; validate positive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_ms: Option<u64>,
}

impl EvalRunConfig {
    /// Resolve independently inherited case overrides without validation.
    ///
    /// A case mode override does not change the inherited interval or total
    /// limit. An omitted case total limit inherits the run limit; it does not
    /// disable it. No total limit is inferred from an idle interval.
    #[must_use]
    pub fn resolved_timeout(&self, case: &EvalCase) -> EvalResolvedTimeout {
        EvalResolvedTimeout {
            timeout_mode: case.timeout_mode.unwrap_or(self.timeout_mode),
            timeout_ms: case.timeout_ms.unwrap_or(self.timeout_ms),
            max_duration_ms: case.max_duration_ms.or(self.max_duration_ms),
        }
    }
}

/// Workspace isolation strategy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalIsolation {
    /// Copy fixture files into the repetition workspace; symlinks are skipped.
    #[default]
    TempCopy,
    /// Run in an empty workspace under the repetition's artifact directory.
    EmptyTemp,
    /// Run directly in the fixture directory, or in an empty workspace when the case has none.
    InPlace,
}

/// Environment capture toggles.
///
/// The runner does not currently consult them: it records the git `HEAD` (when available) and
/// the current working directory whatever their values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalEnvironmentConfig {
    /// Requests git metadata for the current repository.
    pub capture_git: bool,
    /// Requests Bcode executable/version metadata.
    pub capture_bcode_version: bool,
    /// Requests tool version metadata.
    pub capture_tool_versions: bool,
}

impl Default for EvalEnvironmentConfig {
    fn default() -> Self {
        Self {
            capture_git: true,
            capture_bcode_version: true,
            capture_tool_versions: true,
        }
    }
}

/// Weighted score configuration.
///
/// A declared table must set every field except `metrics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalScoreConfig {
    /// Correctness weight.
    pub correctness: f64,
    /// Efficiency weight.
    pub efficiency: f64,
    /// Speed weight.
    pub speed: f64,
    /// Cost weight. Suite validation rejects any value other than zero.
    pub cost: f64,
    /// Stability weight.
    pub stability: f64,
    /// Whether correctness below one also multiplies the overall score by correctness.
    pub correctness_required: bool,
    /// Metric-specific scoring rules.
    #[serde(default)]
    pub metrics: Vec<EvalMetricScoreConfig>,
}

impl Default for EvalScoreConfig {
    fn default() -> Self {
        Self {
            correctness: 0.65,
            efficiency: 0.15,
            speed: 0.10,
            cost: 0.0,
            stability: 0.10,
            correctness_required: true,
            metrics: Vec::new(),
        }
    }
}

/// Suite-level metric scoring rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalMetricScoreConfig {
    /// Metric key.
    pub metric: String,
    /// Direction considered better.
    pub direction: EvalMetricDirection,
    /// Weight for this metric in efficiency scoring.
    pub weight: u32,
    /// Value that scores zero when lower is better, or one when higher is better.
    ///
    /// Without it, a value of at least one scores zero when lower is better and one when higher
    /// is better.
    #[serde(default)]
    pub target: Option<u64>,
}

/// Metric optimization direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalMetricDirection {
    /// Lower values are better.
    LowerIsBetter,
    /// Higher values are better.
    HigherIsBetter,
}

/// Regression thresholds for baseline comparisons.
///
/// Omitting the whole table limits token increase to 15% and latency increase to 25%. A declared
/// table has no such limits unless it sets them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalRegressionConfig {
    /// Minimum acceptable candidate pass rate, from zero to one.
    ///
    /// Checked only for variants that the baseline also has.
    #[serde(default)]
    pub min_pass_rate: Option<f64>,
    /// Maximum allowed token increase in percent.
    #[serde(default)]
    pub max_token_increase_percent: Option<f64>,
    /// Maximum allowed latency increase in percent.
    #[serde(default)]
    pub max_latency_increase_percent: Option<f64>,
    /// Treat any drop in a variant's pass rate from the baseline as a regression.
    #[serde(default = "default_true")]
    pub fail_on_new_failure: bool,
}

impl Default for EvalRegressionConfig {
    fn default() -> Self {
        Self {
            min_pass_rate: None,
            max_token_increase_percent: Some(15.0),
            max_latency_increase_percent: Some(25.0),
            fail_on_new_failure: true,
        }
    }
}

/// Direct model-callable tool invocation configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalDirectToolConfig {
    /// Optional explicit producer plugin id.
    #[serde(default)]
    pub plugin_id: Option<String>,
    /// Tool name.
    pub tool_name: String,
    /// Tool arguments.
    #[serde(default)]
    pub arguments: serde_json::Value,
}

/// Replay configuration for analyzing existing session/event artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalReplayConfig {
    /// JSONL transcript path relative to the suite directory.
    pub transcript: PathBuf,
}

/// A suite variant describing what changes between comparable runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalVariant {
    /// Stable variant id.
    pub id: String,
    /// Optional human-readable name.
    #[serde(default)]
    pub name: Option<String>,
    /// Executor kind.
    #[serde(default)]
    pub executor: EvalExecutorKind,
    /// Optional model profile applied as a configuration override for agent variants.
    #[serde(default)]
    pub profile: Option<String>,
    /// Optional model id set on agent variant sessions; reports also use it to look up pricing.
    #[serde(default)]
    pub model: Option<String>,
    /// Tools an agent variant's agent is restricted to. Empty means no restriction.
    ///
    /// Setup fails if the daemon cannot be made to enable exactly these tools.
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// Command template for command execution, required even if every case overrides it.
    ///
    /// `{{suite_id}}`, `{{case_id}}`, `{{variant_id}}`, `{{workspace}}`, `{{artifact_dir}}`, and
    /// `{{prompt}}` are replaced by shell-quoted values, and `{{repetition}}` by the number.
    #[serde(default)]
    pub command: Option<String>,
    /// Additional environment variables for command variants.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// TOML configuration overlay applied to the isolated daemon for agent and workflow variants.
    ///
    /// The overlay is delivered through the process environment only; it never creates or
    /// modifies declarative configuration files. Requires isolated daemon mode.
    #[serde(default)]
    pub config_toml: Option<String>,
    /// Optional follow-up turn sent on the same session after the main turn completes.
    #[serde(default)]
    pub follow_up: Option<EvalFollowUpConfig>,
    /// Prompt overlays used by command, agent, and workflow variants.
    #[serde(default)]
    pub prompt_overlay: EvalPromptOverlay,
    /// Arbitrary variant metadata.
    ///
    /// The runner reads these keys:
    ///
    /// * `daemon_isolation`: `"isolated"` (default) or `"shared"`, for agent and workflow
    ///   variants.
    /// * `agent_id`: agent selected for agent variant sessions.
    /// * `permission_mode`: `"fail"` (default), `"approve"`, or `"deny"` for agent variant
    ///   permission prompts. On a shared daemon it also applies to the prompts of other sessions.
    /// * `input_cost_per_million_tokens` and `output_cost_per_million_tokens`: rates for agent
    ///   variant cost measurements.
    /// * `model`: model used for report pricing when the `model` field is unset.
    /// * `workflow`: [`WorkflowEvalConfig`] fields for workflow variants.
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// Direct tool invocation settings for `direct_tool` variants.
    #[serde(default)]
    pub direct_tool: Option<EvalDirectToolConfig>,
    /// Replay settings for `replay` variants.
    #[serde(default)]
    pub replay: Option<EvalReplayConfig>,
}

const fn default_timeout_ms() -> u64 {
    60_000
}

/// Executor kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalExecutorKind {
    /// Execute a shell command template.
    #[default]
    Command,
    /// Agent session execution through a public command/API adapter.
    Agent,
    /// Direct tool invocation adapter.
    DirectTool,
    /// A workflow run started through the daemon's workflow service and followed to its end.
    Workflow,
    /// Replay/analyze existing artifacts.
    Replay,
}

/// Prompt overlay applied to a case prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalPromptOverlay {
    /// Text prepended to the case prompt.
    #[serde(default)]
    pub prefix: Option<String>,
    /// Text appended to the case prompt.
    #[serde(default)]
    pub suffix: Option<String>,
    /// System prompt addition metadata. The runner does not apply it.
    #[serde(default)]
    pub system_append: Option<String>,
}

/// A single eval task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCase {
    /// Stable case id.
    pub id: String,
    /// Optional human-readable name.
    #[serde(default)]
    pub name: Option<String>,
    /// Optional fixture directory, relative to the suite directory.
    #[serde(default)]
    pub fixture: Option<PathBuf>,
    /// Prompt/task text.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Optional per-case wall-clock limit or idle interval override.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Optional mode override; omission inherits the run mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_mode: Option<EvalTimeoutMode>,
    /// Optional total execution limit override; omission inherits the run limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_ms: Option<u64>,
    /// Optional case command override.
    #[serde(default)]
    pub command: Option<String>,
    /// Additional environment variables for command variants; these override the variant's.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Judges for this case.
    #[serde(default)]
    pub judges: Vec<EvalJudgeConfig>,
    /// Arbitrary case metadata.
    ///
    /// For workflow variants, the fields of a `workflow` object replace those of the variant's.
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// Direct tool invocation settings for this case, replacing the variant's.
    #[serde(default)]
    pub direct_tool: Option<EvalDirectToolConfig>,
    /// Replay settings for this case, replacing the variant's.
    #[serde(default)]
    pub replay: Option<EvalReplayConfig>,
}

/// Judge configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EvalJudgeConfig {
    /// Compare git diff against an expected patch.
    ///
    /// New untracked files are absent from `git diff`. For a workspace outside git, such as that of
    /// [`EvalIsolation::EmptyTemp`], the diff lists the files with their contents instead: at most
    /// 64 KiB of a file and 1 MiB in total, and only the names of binary files. When contents are
    /// left out, this judge breaks, and so does a [`Self::Regex`] of the diff that finds no match.
    ExactDiff {
        /// Expected patch path relative to suite directory.
        expected_patch: PathBuf,
        /// Whether this judge is required for correctness.
        #[serde(default = "default_true")]
        required: bool,
    },
    /// Run a command in the workspace.
    ///
    /// More than 1 MiB on stdout or stderr is a grader error.
    Command {
        /// Command to execute with `sh -c`; `{{suite_dir}}` is replaced by the suite directory.
        command: String,
        /// Independent validation deadline in milliseconds.
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
        /// Expected exit code.
        #[serde(default)]
        expected_exit_code: i32,
        /// Whether this judge is required for correctness.
        #[serde(default = "default_true")]
        required: bool,
    },
    /// Compare a workspace file against an expected file.
    ///
    /// A missing workspace file fails the judge. A missing expected file is a grader error.
    FileSnapshot {
        /// Workspace-relative file path.
        path: PathBuf,
        /// Expected file path relative to suite directory.
        expected: PathBuf,
        /// Whether this judge is required for correctness.
        #[serde(default = "default_true")]
        required: bool,
    },
    /// Assert regex presence/absence.
    Regex {
        /// Target to inspect.
        target: EvalRegexTarget,
        /// Regex pattern.
        pattern: String,
        /// Whether a match is expected.
        #[serde(default = "default_true")]
        should_match: bool,
        /// Whether this judge is required for correctness.
        #[serde(default = "default_true")]
        required: bool,
    },
    /// Enforce a numeric metric threshold.
    MetricThreshold {
        /// Metric key.
        ///
        /// A missing metric is not measured, which does not pass. Measurements from judges are
        /// recorded after judging, so they are always missing here.
        metric: String,
        /// Inclusive minimum value.
        #[serde(default)]
        min: Option<f64>,
        /// Inclusive maximum value.
        #[serde(default)]
        max: Option<f64>,
        /// Whether this judge is required for correctness.
        #[serde(default = "default_true")]
        required: bool,
        /// Variants this judge applies to. Empty means every variant.
        ///
        /// Judges for variants not listed here are recorded as passed-and-skipped so a
        /// variant-specific expectation (for example cache reuse) does not fail its control.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        variants: Vec<String>,
    },
}

/// Regex judge target.
///
/// Judging a target that the repetition did not write is a grader error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalRegexTarget {
    /// Captured stdout of a command variant, or the run output of a workflow variant.
    Stdout,
    /// Captured stderr; only command variants write it.
    Stderr,
    /// Captured diff; [`EvalJudgeConfig::ExactDiff`] describes which files it covers.
    Diff,
    /// Stdout followed by stderr; only command variants write both.
    Output,
}

/// Run manifest persisted with each run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalRunManifest {
    /// Unique run id.
    pub run_id: String,
    /// Suite id.
    pub suite_id: String,
    /// Suite name.
    pub suite_name: String,
    /// Unix timestamp in milliseconds.
    pub started_unix_ms: u128,
    /// Run artifact root.
    pub output_dir: PathBuf,
    /// Suite path when loaded from disk.
    #[serde(default)]
    pub suite_path: Option<PathBuf>,
    /// Captured environment metadata.
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
}

/// Raw observations emitted during execution and judging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalObservation {
    /// Unix timestamp in milliseconds.
    pub unix_ms: u128,
    /// Observation source.
    pub source: String,
    /// Observation payload.
    pub payload: serde_json::Value,
}

/// Numeric measurements by metric key.
pub type EvalMeasurementSet = BTreeMap<String, f64>;

/// Artifact reference in a run directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalArtifactRef {
    /// Artifact kind.
    pub kind: String,
    /// Artifact location; its base depends on the producer.
    ///
    /// Executor artifacts are relative to the repetition directory, the diff is relative to the
    /// run directory, and command judge logs are absolute.
    pub path: PathBuf,
}

/// Diagnostic emitted by execution or judging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalDiagnostic {
    /// Severity.
    pub severity: EvalDiagnosticSeverity,
    /// Message.
    pub message: String,
}

/// Diagnostic severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalDiagnosticSeverity {
    /// Informational diagnostic.
    Info,
    /// Warning diagnostic.
    Warning,
    /// Error diagnostic.
    Error,
}

/// Judge result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalJudgeResult {
    /// Judge kind label.
    pub kind: String,
    /// Whether the judge passed.
    ///
    /// A judge that does not apply to the variant is recorded as passed and not required, with
    /// the outcome [`EvalOutcome::NotMeasured`].
    pub passed: bool,
    /// What it came to. Absent in results written before outcomes were recorded; use
    /// `effective_outcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<EvalOutcome>,
    /// Whether the judge is required for correctness.
    pub required: bool,
    /// Optional normalized score.
    #[serde(default)]
    pub score: Option<f64>,
    /// Measurements emitted by the judge.
    #[serde(default)]
    pub measurements: EvalMeasurementSet,
    /// Diagnostics emitted by the judge.
    #[serde(default)]
    pub diagnostics: Vec<EvalDiagnostic>,
    /// Artifact refs emitted by the judge.
    #[serde(default)]
    pub artifacts: Vec<EvalArtifactRef>,
}

/// Repetition result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalRepetitionResult {
    /// Case id.
    pub case_id: String,
    /// Variant id.
    pub variant_id: String,
    /// One-based repetition index.
    pub repetition: u32,
    /// Whether the outcome is [`EvalOutcome::Passed`]: execution ended in time without an error
    /// and every required judge passed.
    pub passed: bool,
    /// What it came to. Absent in results written before outcomes were recorded; use
    /// `effective_outcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<EvalOutcome>,
    /// Execution exit code.
    ///
    /// Command variants report the process status, absent if it timed out. Other executors, and
    /// executions that end in an error, report a synthesized code.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Wall time of the execution in milliseconds, without judging. Results written before
    /// outcomes were recorded include judging, even if `outcome` was filled in on loading.
    pub wall_time_ms: u128,
    /// Resolved timeout settings for newly labeled results; not every executor enforces them.
    ///
    /// Absence means historical or unrecorded policy, not an inferred idle or
    /// wall-clock failure classification. Labels do not rewrite prior outcomes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<EvalResolvedTimeout>,
    /// Measurements.
    #[serde(default)]
    pub measurements: EvalMeasurementSet,
    /// Judge results.
    #[serde(default)]
    pub judges: Vec<EvalJudgeResult>,
    /// Diagnostics.
    #[serde(default)]
    pub diagnostics: Vec<EvalDiagnostic>,
    /// Artifacts.
    #[serde(default)]
    pub artifacts: Vec<EvalArtifactRef>,
}

/// Case aggregate result for one variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCaseRunResult {
    /// Case id.
    pub case_id: String,
    /// Variant id.
    pub variant_id: String,
    /// Repetition results.
    pub repetitions: Vec<EvalRepetitionResult>,
    /// Passed repetitions among those that ran, from zero to one.
    ///
    /// Every other outcome counts as no pass; `outcome_counts` tells them apart.
    pub pass_rate: f64,
}

/// Variant aggregate result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalVariantRunResult {
    /// Variant id.
    pub variant_id: String,
    /// Case results.
    pub cases: Vec<EvalCaseRunResult>,
    /// Planned repetitions that never ran, because the run stopped early.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_run: Vec<EvalPlannedRepetition>,
    /// Passed repetitions among those that ran, from zero to one.
    ///
    /// Every other outcome counts as no pass; `outcome_counts` tells them apart.
    pub pass_rate: f64,
    /// Mean of each measurement over the repetitions that report it.
    ///
    /// Repetitions that came to [`EvalOutcome::NotMeasured`] count only for keys that start with
    /// `eval.`.
    pub measurements: EvalMeasurementSet,
    /// Aggregate score.
    pub score: EvalScore,
}

/// Score dimensions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EvalScore {
    /// Correctness score.
    pub correctness: f64,
    /// Efficiency score from the suite's metric rules, or from diff size when none applies.
    pub efficiency: f64,
    /// Speed score: higher for a lower mean wall time, reaching zero at 60 seconds.
    pub speed: f64,
    /// Cost score. The runner always records zero.
    pub cost: f64,
    /// Stability score: one minus the variance of the per-case pass rates.
    pub stability: f64,
    /// Weighted overall score.
    pub overall: f64,
}

/// Full run result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalRunResult {
    /// Manifest.
    pub manifest: EvalRunManifest,
    /// Variant results.
    pub variants: Vec<EvalVariantRunResult>,
    /// Cross-variant comparison outcomes declared by the suite.
    #[serde(default)]
    pub comparisons: Vec<EvalComparisonResult>,
    /// Whether every planned repetition ran and passed and every required comparison held.
    ///
    /// When suite metadata sets `require_paired_quality`, the paired quality report must pass too.
    pub passed: bool,
    /// What it came to. Absent in results written before outcomes were recorded; use
    /// `effective_outcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<EvalOutcome>,
}

/// Comparison of the variants of one or more runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalComparisonReport {
    /// Compared run ids.
    pub run_ids: Vec<String>,
    /// Variant with the highest overall score among those with a passed repetition.
    #[serde(default)]
    pub winner: Option<String>,
    /// One summary per variant id; when runs share an id, the last run's values are kept.
    pub variants: Vec<EvalComparisonVariant>,
    /// Notes on the comparison, such as a missing baseline.
    #[serde(default)]
    pub diagnostics: Vec<EvalDiagnostic>,
}

/// Variant comparison summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalComparisonVariant {
    /// Variant id.
    pub variant_id: String,
    /// Pass rate.
    pub pass_rate: f64,
    /// Repetitions by outcome; empty in reports written before outcomes were recorded.
    #[serde(default)]
    pub outcomes: EvalOutcomeCounts,
    /// Overall score.
    pub overall_score: f64,
    /// Aggregate measurements.
    pub measurements: EvalMeasurementSet,
}

/// Baseline record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalBaseline {
    /// Suite id.
    pub suite_id: String,
    /// Baseline run id.
    pub run_id: String,
    /// Path to the baseline run; a relative path resolves against the current directory.
    pub run_path: PathBuf,
}

/// Regression report against a baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalRegressionReport {
    /// Baseline run id.
    pub baseline_run_id: String,
    /// Candidate run id.
    pub candidate_run_id: String,
    /// Whether regressions were detected. False does not mean the candidate held up; see
    /// `outcome`.
    pub regressed: bool,
    /// [`EvalOutcome::Failed`] for a regression, otherwise [`EvalOutcome::NotMeasured`] when
    /// something could not be compared or either run has repetitions without a verdict. Absent in
    /// older reports; use `effective_outcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<EvalOutcome>,
    /// Diagnostics.
    pub diagnostics: Vec<EvalDiagnostic>,
}

/// Improvement campaign metadata for multi-generation eval self-improvement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalImprovementCampaign {
    /// Campaign schema version.
    pub schema_version: u32,
    /// Stable campaign id.
    pub id: String,
    /// Human-readable campaign name.
    pub name: String,
    /// Suite path used to create the campaign.
    pub suite_path: PathBuf,
    /// Suite id captured at campaign creation.
    pub suite_id: String,
    /// Unix timestamp in milliseconds when the campaign was created.
    pub created_unix_ms: u128,
    /// Campaign artifact root.
    pub output_dir: PathBuf,
    /// Baseline generation id.
    pub baseline_generation_id: String,
    /// Most recently recorded generation id, on any branch.
    #[serde(default)]
    pub latest_generation_id: Option<String>,
    /// Generation last promoted or recorded as improved on its parent; initially the baseline.
    ///
    /// It is not necessarily the best one.
    #[serde(default)]
    pub best_generation_id: Option<String>,
    /// Campaign objective used as the default viewer lens.
    #[serde(default)]
    pub objective: EvalImprovementObjective,
    /// Arbitrary campaign metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// Campaign objective/display lens for eval improvement history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalImprovementObjective {
    /// Track improvement over generations.
    #[default]
    Progression,
    /// Emphasize each generation's delta from its parent.
    ParentComparison,
    /// Emphasize each generation's delta from the baseline.
    BaselineComparison,
    /// Compare selected variants/generations.
    VariantComparison,
}

/// Generation record for one eval improvement attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalImprovementGeneration {
    /// Generation id, for example `0003`.
    pub id: String,
    /// Parent generation id.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Branch name.
    pub branch: String,
    /// Unix timestamp in milliseconds when created.
    pub created_unix_ms: u128,
    /// Delta that produced this generation.
    pub delta: EvalImprovementDelta,
    /// Eval run directory for this generation, when available.
    #[serde(default)]
    pub run_dir: Option<PathBuf>,
    /// Comparison against parent; `None` when this generation or its parent has no run.
    #[serde(default)]
    pub vs_parent: Option<EvalImprovementMetricDeltaSet>,
    /// Comparison against baseline; `None` when this generation or the baseline has no run.
    #[serde(default)]
    pub vs_baseline: Option<EvalImprovementMetricDeltaSet>,
    /// Verdict for this generation.
    pub verdict: EvalImprovementVerdict,
    /// Arbitrary generation metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// Improvement delta metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalImprovementDelta {
    /// Delta kind.
    pub kind: EvalImprovementDeltaKind,
    /// Short human-readable summary.
    pub summary: String,
    /// Affected files, relative to repository root when possible.
    #[serde(default)]
    pub affected_files: Vec<PathBuf>,
    /// Runtime surfaces affected by this delta.
    #[serde(default)]
    pub affected_surfaces: Vec<String>,
    /// Patch path relative to the generation directory.
    #[serde(default)]
    pub patch_path: Option<PathBuf>,
    /// Overlay paths relative to the generation directory.
    #[serde(default)]
    pub overlay_paths: Vec<PathBuf>,
    /// LLM or human rationale for this change.
    #[serde(default)]
    pub rationale: Option<String>,
    /// Expected impact before running the generation.
    #[serde(default)]
    pub expected_impact: Option<String>,
    /// Risk level.
    pub risk: EvalImprovementRisk,
}

/// Kinds of eval improvement deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalImprovementDeltaKind {
    /// Baseline generation with no change.
    Baseline,
    /// Temporary system prompt overlay.
    SystemPromptOverlay,
    /// Patch to the real system prompt source/configuration.
    SystemPromptPatch,
    /// Temporary tool description overlay.
    ToolDescriptionOverlay,
    /// Patch to tool schema.
    ToolSchemaPatch,
    /// Patch to tool implementation behavior.
    ToolBehaviorPatch,
    /// Temporary agent profile overlay.
    AgentProfileOverlay,
    /// Temporary permission policy overlay.
    PermissionPolicyOverlay,
    /// Model or model-parameter change.
    ModelChange,
    /// Eval case change.
    EvalCaseChange,
    /// Judge change.
    JudgeChange,
    /// Score configuration change.
    ScoringChange,
    /// Multiple change kinds.
    Mixed,
}

/// Risk level for an improvement proposal or delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalImprovementRisk {
    /// Low-risk isolated overlay or documentation-only change.
    Low,
    /// Medium-risk behavior/configuration change.
    Medium,
    /// High-risk source, policy, or broad prompt change.
    High,
}

/// Improvement verdict for a generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalImprovementVerdict {
    /// Verdict status.
    pub status: EvalImprovementVerdictStatus,
    /// Human-readable rationale.
    #[serde(default)]
    pub rationale: Option<String>,
    /// Whether this generation improved on its parent, which recommends it for promotion.
    ///
    /// Promoting or rejecting the generation sets it to false.
    ///
    /// A reviewer may promote a generation without it, but `decide_improvement_generation`
    /// refuses one that was never compared with a parent.
    pub promotable: bool,
    /// Actor responsible for a terminal human decision.
    #[serde(default)]
    pub decided_by: Option<String>,
    /// Unix timestamp in milliseconds for the terminal human decision.
    #[serde(default)]
    pub decided_unix_ms: Option<u128>,
}

/// Verdict status for an improvement generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalImprovementVerdictStatus {
    /// Baseline generation.
    Baseline,
    /// Pass rate rose against the parent.
    Improved,
    /// Pass rate fell against the parent.
    Regressed,
    /// Pass rate is unchanged against the parent.
    Mixed,
    /// Needs human review or additional evals.
    NeedsReview,
    /// There is no parent run to compare with, so nothing is known about an improvement.
    NoBaseline,
    /// Rejected.
    Rejected,
    /// Promoted.
    Promoted,
}

/// Metric deltas for comparing generations.
pub type EvalImprovementMetricDeltaSet = BTreeMap<String, EvalImprovementMetricDelta>;

/// One metric delta value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalImprovementMetricDelta {
    /// Previous value; `None` when the previous run lacks the metric.
    #[serde(default)]
    pub before: Option<f64>,
    /// Current value.
    #[serde(default)]
    pub after: Option<f64>,
    /// Absolute delta, `after - before`.
    #[serde(default)]
    pub absolute: Option<f64>,
    /// Percent delta; `None` when `before` is zero or a value is absent.
    #[serde(default)]
    pub percent: Option<f64>,
}

/// Improvement proposal captured before a generation is created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalImprovementProposal {
    /// Proposal id.
    pub id: String,
    /// Proposed delta kind.
    pub kind: EvalImprovementDeltaKind,
    /// Proposal summary.
    pub summary: String,
    /// Evidence supporting the proposal.
    #[serde(default)]
    pub evidence: Vec<String>,
    /// Candidate change description.
    pub candidate_change: String,
    /// Expected impact.
    #[serde(default)]
    pub expected_impact: Option<String>,
    /// Risk level.
    pub risk: EvalImprovementRisk,
    /// Whether source changes are required.
    pub requires_code_change: bool,
    /// Whether human review is required before promotion.
    pub requires_human_review: bool,
}

const fn default_true() -> bool {
    true
}

#[cfg(test)]
mod timeout_tests {
    use super::{
        EvalCase, EvalRepetitionResult, EvalResolvedTimeout, EvalRunConfig, EvalTimeoutMode,
    };
    use serde_json::json;

    fn case() -> EvalCase {
        serde_json::from_value(json!({ "id": "case" })).unwrap()
    }

    #[test]
    fn historical_configuration_keeps_wall_clock_semantics() {
        let run: EvalRunConfig = serde_json::from_value(json!({
            "repetitions": 1,
            "timeout_ms": 180_000,
            "isolation": "temp_copy",
            "randomize_case_order": false,
            "fail_fast": false
        }))
        .unwrap();
        assert_eq!(run.timeout_mode, EvalTimeoutMode::WallClock);
        assert_eq!(run.max_duration_ms, None);
        assert_eq!(EvalRunConfig::default().timeout_ms, 60_000);
        assert_eq!(
            EvalRunConfig::default().timeout_mode,
            EvalTimeoutMode::WallClock
        );
        let resolved = run.resolved_timeout(&case());
        assert_eq!(resolved.timeout_mode, EvalTimeoutMode::WallClock);
        assert_eq!(resolved.timeout_ms, 180_000);
        assert_eq!(resolved.max_duration_ms, None);
    }

    #[test]
    fn explicit_idle_mode_round_trips_without_an_implicit_total_limit() {
        let mut value = serde_json::to_value(EvalRunConfig::default()).unwrap();
        value["timeout_mode"] = json!("idle");
        value["timeout_ms"] = json!(180_000);
        let run: EvalRunConfig = serde_json::from_value(value).unwrap();
        let resolved = run.resolved_timeout(&case());
        assert_eq!(
            serde_json::to_value(resolved).unwrap(),
            json!({ "timeout_mode": "idle", "timeout_ms": 180_000 })
        );
        let encoded = serde_json::to_value(&run).unwrap();
        assert_eq!(encoded["timeout_mode"], "idle");
        assert!(encoded.get("max_duration_ms").is_none());
        assert_eq!(
            serde_json::from_value::<EvalRunConfig>(encoded).unwrap(),
            run
        );
    }

    #[test]
    fn case_overrides_inherit_independently() {
        let run = EvalRunConfig {
            timeout_mode: EvalTimeoutMode::Idle,
            timeout_ms: 180_000,
            max_duration_ms: Some(900_000),
            ..EvalRunConfig::default()
        };
        let mut task = case();
        assert_eq!(run.resolved_timeout(&task).max_duration_ms, Some(900_000));
        task.timeout_ms = Some(45_000);
        let interval_override = run.resolved_timeout(&task);
        assert_eq!(interval_override.timeout_mode, EvalTimeoutMode::Idle);
        assert_eq!(interval_override.timeout_ms, 45_000);
        assert_eq!(interval_override.max_duration_ms, Some(900_000));
        task.timeout_mode = Some(EvalTimeoutMode::WallClock);
        task.max_duration_ms = Some(30_000);
        assert_eq!(
            run.resolved_timeout(&task),
            EvalResolvedTimeout {
                timeout_mode: EvalTimeoutMode::WallClock,
                timeout_ms: 45_000,
                max_duration_ms: Some(30_000),
            }
        );
        let encoded = serde_json::to_value(&task).unwrap();
        assert_eq!(encoded["timeout_mode"], "wall_clock");
        assert_eq!(encoded["max_duration_ms"], 30_000);
        assert_eq!(serde_json::from_value::<EvalCase>(encoded).unwrap(), task);
    }

    #[test]
    fn resolution_preserves_values_for_adapter_validation() {
        let run = EvalRunConfig {
            timeout_ms: 0,
            max_duration_ms: Some(0),
            ..EvalRunConfig::default()
        };
        let resolved = run.resolved_timeout(&case());
        assert_eq!(resolved.timeout_ms, 0);
        assert_eq!(resolved.max_duration_ms, Some(0));
    }

    #[test]
    fn unknown_future_modes_and_resolved_fields_fail_closed() {
        assert!(serde_json::from_value::<EvalTimeoutMode>(json!("future")).is_err());
        let mut run = serde_json::to_value(EvalRunConfig::default()).unwrap();
        run["timeout_mode"] = json!("future");
        assert!(serde_json::from_value::<EvalRunConfig>(run).is_err());
        assert!(
            serde_json::from_value::<EvalCase>(json!({
                "id": "case", "timeout_mode": "future"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<EvalResolvedTimeout>(json!({
                "timeout_mode": "idle", "timeout_ms": 180_000, "future": true
            }))
            .is_err()
        );
    }

    #[test]
    fn result_labels_do_not_reinterpret_historical_failures() {
        let historical = json!({
            "case_id": "case", "variant_id": "direct", "repetition": 1,
            "passed": false, "wall_time_ms": 180_001
        });
        let mut result: EvalRepetitionResult = serde_json::from_value(historical).unwrap();
        assert_eq!(result.timeout, None);
        assert!(
            serde_json::to_value(&result)
                .unwrap()
                .get("timeout")
                .is_none()
        );
        result.timeout = Some(EvalResolvedTimeout {
            timeout_mode: EvalTimeoutMode::Idle,
            timeout_ms: 180_000,
            max_duration_ms: Some(900_000),
        });
        let encoded = serde_json::to_value(&result).unwrap();
        assert_eq!(encoded["timeout"]["timeout_mode"], "idle");
        assert!(!result.passed);
        assert_eq!(result.wall_time_ms, 180_001);
        assert_eq!(
            serde_json::from_value::<EvalRepetitionResult>(encoded).unwrap(),
            result
        );
    }
}
