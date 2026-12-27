#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
#![allow(
    clippy::cast_precision_loss,
    clippy::format_push_string,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::trivially_copy_pass_by_ref
)]

//! Leaf eval runner, judges, reports, comparisons, and baselines for Bcode.

mod agent_cleanup;
mod agent_progress;
mod xray_capture;
pub use xray_capture::{
    CaptureLimits, EvalXrayAggregate, EvalXrayAggregation, EvalXrayCapture, EvalXrayEvidence,
    EvalXraySegment, EvalXraySessionEvidence, ExecutionReadinessReceipt, with_xray_capture,
};

pub mod diagnosis;
mod introspection;
/// Independently scored per-feature judgement comparisons.
pub mod judgement_benchmark;
/// Bounded public-consumer benchmark capture.
pub mod judgement_capture;
mod paired;
mod process;
/// Offline six-feature acceptance fixtures and measured comparative quality reports.
pub mod quality;
mod repetition;
mod schedule;
mod sdk;
mod statistics;

/// Explicitly export and validate a bounded retained event window's context observations.
///
/// Retains sensitive captures under `output_directory`; returned JSON contains metadata only.
/// Caller must authorize export and select a safe output directory. This does not read session
/// databases, prove window completeness, or claim delivery/quality. Unavailable exports are results.
///
/// # Errors
/// Rejects more than 3200 events, foreign sessions, duplicate sequences, unsupported event schemas,
/// or failures writing explicitly requested artifacts. Validation happens before export side effects.
pub async fn inspect_session_context_observations(
    client: &bcode_client::BcodeClient,
    session_id: bcode_session_models::SessionId,
    events: &[bcode_session_models::SessionEvent],
    output_directory: &std::path::Path,
) -> Result<serde_json::Value, EvalError> {
    trace_exports::inspect_context_observations(client, session_id, events, output_directory).await
}

mod trace_exports;
mod workflow;

pub use sdk::{
    AgentStepCount, LatencyAtMost, NoopSdkEvalObserver, OutputContains, SDK_EVAL_RUN_FILENAME,
    SDK_EVAL_RUN_SCHEMA_VERSION, SdkCriterionScore, SdkEvalCase, SdkEvalCaseResult,
    SdkEvalCriterion, SdkEvalError, SdkEvalObserver, SdkEvalProvenance, SdkEvalReport, SdkEvalRun,
    SdkEvalRunConfig, SdkEvalRunEvent, SdkEvalSubject, SdkEvaluator, StructuredEquals,
    ToolTraceCount, UsageAtMost, load_sdk_eval_run, write_sdk_eval_run,
};

/// The SDK evaluation artifact contract generated from `bpdl/sdk-artifact.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod sdk_artifact_bpdl {
    include!(concat!(env!("OUT_DIR"), "/sdk_artifact.rs"));
}

/// Interface identity, operations and endpoints of `eval-sdk-artifact/v1`: the bundled eval
/// plugin loads persisted SDK evaluation runs through it.
pub use sdk_artifact_bpdl::eval_sdk_artifact as sdk_artifact_contract;

use bcode_agent_profile::TypedServiceEndpoint;
use bcode_agent_profile::contract::client::AgentContextEndpoint;
use bcode_eval_models::{
    CURRENT_IMPROVEMENT_SCHEMA_VERSION, CURRENT_SCHEMA_VERSION, EvalArtifactRef, EvalBaseline,
    EvalCase, EvalCaseRunResult, EvalComparisonReport, EvalComparisonResult, EvalComparisonVariant,
    EvalDiagnostic, EvalDiagnosticSeverity, EvalExecutorKind, EvalImprovementCampaign,
    EvalImprovementDelta, EvalImprovementDeltaKind, EvalImprovementGeneration,
    EvalImprovementMetricDelta, EvalImprovementMetricDeltaSet, EvalImprovementObjective,
    EvalImprovementRisk, EvalImprovementVerdict, EvalImprovementVerdictStatus, EvalIsolation,
    EvalJudgeConfig, EvalJudgeResult, EvalMeasurementSet, EvalMetricDirection, EvalObservation,
    EvalOutcome, EvalRegexTarget, EvalRegressionReport, EvalRepetitionResult, EvalRunManifest,
    EvalRunResult, EvalSuite, EvalVariant, EvalVariantRunResult,
};
use bcode_plugin_sdk::path::display_from_current_dir;
use regex::Regex;
use repetition::{ExecutionOutput, RunContext};
use serde::Serialize;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Errors produced by eval loading, execution, judging, and reporting.
#[derive(Debug, Error)]
pub enum EvalError {
    /// Filesystem operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization/deserialization failed.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// TOML deserialization failed.
    #[error("TOML error: {0}")]
    TomlDeserialize(#[from] toml::de::Error),
    /// TOML serialization failed.
    #[error("TOML serialization error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    /// Suite validation failed.
    #[error("suite validation failed: {0}")]
    Validation(String),
    /// Requested executor is not supported by the selected configuration.
    /// This crate does not currently produce it.
    #[error("unsupported executor for variant {variant_id}: {reason}")]
    UnsupportedExecutor {
        /// Variant selecting the unsupported executor.
        variant_id: String,
        /// Actionable unsupported-executor reason.
        reason: String,
    },
    /// A command failed before producing an exit status.
    /// This crate does not currently produce it.
    #[error("command failed: {0}")]
    Command(String),
    /// Client operation failed.
    #[error("client error: {0}")]
    Client(String),
    /// Config override failed. This crate does not currently produce it.
    #[error("config error: {0}")]
    Config(String),
    /// Regex compilation failed.
    #[error("regex error: {0}")]
    Regex(#[from] regex::Error),
}

/// Options for running a suite.
#[derive(Debug, Clone)]
pub struct EvalRunOptions {
    /// Suite manifest path.
    pub suite_path: PathBuf,
    /// Output root. Defaults to `target/bcode-evals/runs`.
    pub output_root: PathBuf,
    /// Optional explicit run id. One whose directory already holds files is refused, so a run never
    /// starts from the leftovers of an earlier one.
    pub run_id: Option<String>,
}

impl EvalRunOptions {
    /// Create run options for a suite with default output root.
    #[must_use]
    pub fn new(suite_path: impl Into<PathBuf>) -> Self {
        Self {
            suite_path: suite_path.into(),
            output_root: PathBuf::from("target/bcode-evals/runs"),
            run_id: None,
        }
    }
}

/// Load and validate a suite from a TOML file.
///
/// # Errors
///
/// Returns an error when the file cannot be read, parsed, or validated.
pub fn load_suite(path: impl AsRef<Path>) -> Result<EvalSuite, EvalError> {
    let contents = fs::read_to_string(path)?;
    let suite = toml::from_str::<EvalSuite>(&contents)?;
    validate_suite(&suite)?;
    Ok(suite)
}

/// Validate a suite.
///
/// # Errors
///
/// Returns an error when ids/configuration are missing or inconsistent.
pub fn validate_suite(suite: &EvalSuite) -> Result<(), EvalError> {
    if suite.schema_version != CURRENT_SCHEMA_VERSION {
        return Err(EvalError::Validation(format!(
            "unsupported schema_version {}; expected {CURRENT_SCHEMA_VERSION}",
            suite.schema_version
        )));
    }
    validate_id("suite", &suite.id)?;
    if !suite.score.cost.is_finite() || suite.score.cost != 0.0 {
        return Err(EvalError::Validation(
            "cost-weighted scoring is unsupported without an explicit normalized cost score contract; set score.cost = 0".into(),
        ));
    }
    if suite.variants.is_empty() {
        return Err(EvalError::Validation(
            "suite must define at least one variant".into(),
        ));
    }
    if suite.run.repetitions == 0 {
        return Err(EvalError::Validation(
            "run.repetitions must be at least 1".into(),
        ));
    }
    if suite.run.timeout_ms == 0
        || suite.run.max_duration_ms == Some(0)
        || suite
            .cases
            .iter()
            .any(|case| case.timeout_ms == Some(0) || case.max_duration_ms == Some(0))
    {
        return Err(EvalError::Validation(
            "execution timeout intervals must be positive".into(),
        ));
    }
    if suite.cases.is_empty() {
        return Err(EvalError::Validation(
            "suite must define at least one case".into(),
        ));
    }
    if suite
        .metadata
        .get("capture_allowance_ms")
        .is_some_and(|value| value.as_u64().is_none_or(|value| value == 0))
    {
        return Err(EvalError::Validation(
            "capture_allowance_ms must be a positive integer".into(),
        ));
    }
    if suite
        .metadata
        .get("paired_schedule_seed")
        .is_some_and(|value| value.as_u64().is_none())
    {
        return Err(EvalError::Validation(
            "paired_schedule_seed must be an unsigned integer".into(),
        ));
    }
    if suite
        .metadata
        .get("require_paired_quality")
        .is_some_and(|value| value.as_bool().is_none())
    {
        return Err(EvalError::Validation(
            "require_paired_quality must be boolean".into(),
        ));
    }
    let mut variant_ids = std::collections::BTreeSet::new();
    for variant in &suite.variants {
        validate_id("variant", &variant.id)?;
        if !variant_ids.insert(&variant.id) {
            return Err(EvalError::Validation(format!(
                "duplicate variant id {}",
                variant.id
            )));
        }
        if variant.executor == EvalExecutorKind::Command && variant.command.is_none() {
            return Err(EvalError::Validation(format!(
                "command variant {} must define command",
                variant.id
            )));
        }
        if variant.executor == EvalExecutorKind::Workflow {
            for case in &suite.cases {
                workflow::config(case, variant)?;
            }
        }
        if let Some(config_toml) = &variant.config_toml {
            if !matches!(
                variant.executor,
                EvalExecutorKind::Agent | EvalExecutorKind::Workflow
            ) {
                return Err(EvalError::Validation(format!(
                    "variant {} sets config_toml but only agent and workflow variants accept a \
                     config overlay",
                    variant.id
                )));
            }
            if agent_daemon_isolation_mode(variant) == "shared" {
                return Err(EvalError::Validation(format!(
                    "variant {} sets config_toml with daemon_isolation = \"shared\"; a config \
                     overlay can only be applied to an isolated daemon",
                    variant.id
                )));
            }
            toml::from_str::<toml::Value>(config_toml).map_err(|error| {
                EvalError::Validation(format!(
                    "variant {} config_toml is not valid TOML: {error}",
                    variant.id
                ))
            })?;
        }
        if let Some(follow_up) = &variant.follow_up {
            if variant.executor != EvalExecutorKind::Agent {
                return Err(EvalError::Validation(format!(
                    "variant {} sets follow_up but only agent variants send follow-up turns",
                    variant.id
                )));
            }
            if follow_up.prompt.trim().is_empty() {
                return Err(EvalError::Validation(format!(
                    "variant {} follow_up.prompt must not be empty",
                    variant.id
                )));
            }
            if follow_up.restart_daemon && agent_daemon_isolation_mode(variant) == "shared" {
                return Err(EvalError::Validation(format!(
                    "variant {} sets follow_up.restart_daemon with daemon_isolation = \"shared\"; \
                     only an isolated daemon may be restarted by an eval",
                    variant.id
                )));
            }
        }
    }
    let mut comparison_ids = std::collections::BTreeSet::new();
    for comparison in &suite.comparisons {
        validate_id("comparison", &comparison.id)?;
        if !comparison_ids.insert(&comparison.id) {
            return Err(EvalError::Validation(format!(
                "duplicate comparison id {}",
                comparison.id
            )));
        }
        for variant in [&comparison.variant, &comparison.baseline_variant] {
            if !variant_ids.contains(variant) {
                return Err(EvalError::Validation(format!(
                    "comparison {} references unknown variant {variant}",
                    comparison.id
                )));
            }
        }
        if comparison.variant == comparison.baseline_variant {
            return Err(EvalError::Validation(format!(
                "comparison {} compares variant {} with itself",
                comparison.id, comparison.variant
            )));
        }
        if comparison.max_ratio.is_none() == comparison.min_ratio.is_none() {
            return Err(EvalError::Validation(format!(
                "comparison {} must set exactly one of max_ratio or min_ratio",
                comparison.id
            )));
        }
        if comparison.metric.trim().is_empty() {
            return Err(EvalError::Validation(format!(
                "comparison {} metric must not be empty",
                comparison.id
            )));
        }
    }
    let mut case_ids = std::collections::BTreeSet::new();
    for case in &suite.cases {
        validate_id("case", &case.id)?;
        if !case_ids.insert(&case.id) {
            return Err(EvalError::Validation(format!(
                "duplicate case id {}",
                case.id
            )));
        }
        if case.judges.is_empty() {
            return Err(EvalError::Validation(format!(
                "case {} must define at least one judge",
                case.id
            )));
        }
        for judge in &case.judges {
            if let EvalJudgeConfig::MetricThreshold { variants, .. } = judge {
                for variant in variants {
                    if !variant_ids.contains(variant) {
                        return Err(EvalError::Validation(format!(
                            "case {} metric_threshold judge references unknown variant {variant}",
                            case.id
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Run a suite and persist all artifacts.
///
/// # Errors
///
/// Returns an error when suite loading or report writing fails. A repetition that cannot be
/// prepared, executed or judged is recorded with that outcome, not returned.
///
/// # Panics
///
/// Panics when called from within a Tokio runtime for a suite with agent, direct-tool or workflow
/// variants.
pub fn run_suite(options: &EvalRunOptions) -> Result<EvalRunResult, EvalError> {
    run_loaded_suite(options, load_suite(&options.suite_path)?)
}

use std::cell::Cell;
use std::time::Duration;

/// One synchronous eval execution budget, including reserved settlement inspection time.
#[derive(Debug, Clone, Copy)]
pub struct EvalExecutionBudget {
    execution_deadline: Instant,
    deadline: Instant,
}

impl EvalExecutionBudget {
    /// Start a positive total budget now, reserving up to 30 seconds for reconciliation.
    ///
    /// # Errors
    /// Rejects zero or unrepresentable durations.
    pub fn new(total: Duration) -> Result<Self, EvalError> {
        if total.is_zero() {
            return Err(EvalError::Validation(
                "execution budget must be positive".into(),
            ));
        }
        let now = Instant::now();
        let deadline = now
            .checked_add(total)
            .ok_or_else(|| EvalError::Validation("execution budget is unrepresentable".into()))?;
        let reserve = (total / 4).min(Duration::from_secs(30));
        let execution_deadline = deadline.checked_sub(reserve).ok_or_else(|| {
            EvalError::Validation("execution budget reserve is unrepresentable".into())
        })?;
        Ok(Self {
            execution_deadline,
            deadline,
        })
    }
}

thread_local! {
    // The suite runner is synchronous. Scoped propagation never crosses async tasks or threads.
    static EXECUTION_BUDGET: Cell<Option<EvalExecutionBudget>> = const { Cell::new(None) };
}

fn remaining_execution_budget(reconciliation: bool) -> Option<Duration> {
    EXECUTION_BUDGET.with(|slot| {
        slot.get().map(|budget| {
            let deadline = if reconciliation {
                budget.deadline
            } else {
                budget.execution_deadline
            };
            deadline.saturating_duration_since(Instant::now())
        })
    })
}

#[must_use]
fn budget_allowance(allowance: Duration, reconciliation: bool) -> Duration {
    remaining_execution_budget(reconciliation)
        .map_or(allowance, |remaining| allowance.min(remaining))
}

/// Run a suite with one end-to-end deadline; no background execution is abandoned.
///
/// # Errors
/// Returns normal suite errors or rejects nested execution and unsupported executors.
/// Budgeted execution supports the synchronous command executor only.
/// Exhaustion preserves partial evidence; cancellation verification does not imply absence of effects.
pub fn run_loaded_suite_with_execution_budget(
    options: &EvalRunOptions,
    suite: EvalSuite,
    budget: EvalExecutionBudget,
) -> Result<EvalRunResult, EvalError> {
    if suite
        .variants
        .iter()
        .any(|variant| variant.executor != EvalExecutorKind::Command)
    {
        return Err(EvalError::Validation(
            "budgeted execution supports the command executor only".into(),
        ));
    }
    with_execution_budget(budget, || {
        if remaining_execution_budget(false).is_some_and(|remaining| remaining.is_zero()) {
            return Err(EvalError::Validation(
                "execution deadline expired before suite admission".into(),
            ));
        }
        run_loaded_suite(options, suite)
    })
}

fn with_execution_budget<T>(
    budget: EvalExecutionBudget,
    execute: impl FnOnce() -> Result<T, EvalError>,
) -> Result<T, EvalError> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            EXECUTION_BUDGET.with(|slot| slot.set(None));
        }
    }
    let occupied = EXECUTION_BUDGET.with(|slot| {
        if slot.get().is_some() {
            true
        } else {
            slot.set(Some(budget));
            false
        }
    });
    if occupied {
        return Err(EvalError::Validation(
            "nested execution budget unsupported".into(),
        ));
    }
    let _reset = Reset;
    execute()
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Execute an already-loaded suite without an additional caller execution budget.
/// Relative resources resolve against the explicit suite locator; configured suite limits remain.
///
/// # Errors
/// Returns validation and report-writing errors. A repetition that cannot be prepared, executed or
/// judged is recorded with that outcome, and the others still run.
///
/// # Panics
/// Panics when called from within a Tokio runtime for a suite with agent, direct-tool or workflow
/// variants.
pub fn run_loaded_suite(
    options: &EvalRunOptions,
    mut suite: EvalSuite,
) -> Result<EvalRunResult, EvalError> {
    validate_suite(&suite)?;
    let suite_dir = parent_dir(&options.suite_path).canonicalize()?;
    suite.metadata.insert(
        "suite_dir".into(),
        serde_json::Value::String(suite_dir.display().to_string()),
    );
    let run_id = options
        .run_id
        .clone()
        .unwrap_or_else(|| default_run_id(&suite.id));
    let output_dir = options.output_root.join(&run_id);
    create_run_dir(&output_dir)?;
    // Subprocesses execute in workspaces, not the CLI's cwd. Absolute artifact
    // locators must survive that boundary (including prepared admission output).
    let output_dir = output_dir.canonicalize()?;
    let manifest = EvalRunManifest {
        run_id,
        suite_id: suite.id.clone(),
        suite_name: suite.name.clone(),
        started_unix_ms: unix_ms(),
        output_dir: output_dir.clone(),
        suite_path: Some(options.suite_path.clone()),
        environment: capture_environment(),
    };
    write_json(output_dir.join("run.json"), &manifest)?;
    fs::write(
        output_dir.join("suite.snapshot.toml"),
        toml::to_string_pretty(&suite)?,
    )?;
    append_event(&output_dir, "run_started", &manifest)?;
    let total_repetitions =
        suite.variants.len() * suite.cases.len() * suite.run.repetitions as usize;
    progress(format!(
        "eval run started: {} ({}) — {} variants × {} cases × {} reps = {} repetitions",
        manifest.run_id,
        suite.name,
        suite.variants.len(),
        suite.cases.len(),
        suite.run.repetitions,
        total_repetitions
    ));

    let context = RunContext {
        suite: &suite,
        suite_dir: &suite_dir,
        output_dir: &output_dir,
        run_id: &manifest.run_id,
    };
    let variants = if let Some(seed) = suite
        .metadata
        .get("paired_schedule_seed")
        .and_then(serde_json::Value::as_u64)
    {
        schedule::run(context, seed)?
    } else {
        let mut variants = Vec::new();
        for variant in &suite.variants {
            let mut case_results = Vec::new();
            for case in &suite.cases {
                let result = run_case_variant(context, case, variant)?;
                let failed = result.repetitions.iter().any(|rep| !rep.passed);
                case_results.push(result);
                if failed && suite.run.fail_fast {
                    break;
                }
            }
            variants.push(aggregate_variant(&suite, variant, case_results));
        }
        variants
    };
    let comparisons = evaluate_comparisons(&suite, &variants);
    for comparison in &comparisons {
        progress(format!(
            "comparison {}: {} — {}",
            comparison.id,
            comparison.effective_outcome(),
            comparison.detail
        ));
    }
    let planned_blocks: Vec<_> = suite
        .cases
        .iter()
        .flat_map(|case| {
            (1..=suite.run.repetitions).map(|repetition| (case.id.clone(), repetition))
        })
        .collect();
    let paired = paired::report_with_schedule(&variants, &planned_blocks);
    write_json(output_dir.join("paired.json"), &paired)?;
    let paired_passed = !suite
        .metadata
        .get("require_paired_quality")
        .is_some_and(|value| value == true)
        || paired["passed"] == true;
    let mut result = EvalRunResult {
        manifest,
        variants,
        comparisons,
        passed: true,
        outcome: None,
    };
    let mut outcome = result.effective_outcome();
    if outcome == EvalOutcome::Passed && !paired_passed {
        // Every repetition passed, so no pair regressed: the gate missed pairs or evidence.
        outcome = EvalOutcome::NotMeasured;
    }
    result.passed = outcome == EvalOutcome::Passed;
    result.outcome = Some(outcome);
    write_json(output_dir.join("summary.json"), &result)?;
    fs::write(
        output_dir.join("summary.md"),
        render_summary_markdown(&result),
    )?;
    append_event(&output_dir, "run_finished", &result)?;
    progress(format!(
        "eval run finished: {} — {outcome} summary={}",
        result.manifest.run_id,
        display_from_current_dir(output_dir.join("summary.md"))
    ));
    Ok(result)
}

/// Evaluate suite-level cross-variant comparisons against aggregated variant measurements.
#[must_use]
pub fn evaluate_comparisons(
    suite: &EvalSuite,
    variants: &[EvalVariantRunResult],
) -> Vec<EvalComparisonResult> {
    suite
        .comparisons
        .iter()
        .map(|criterion| {
            let lookup = |variant_id: &str| {
                variants
                    .iter()
                    .find(|variant| variant.variant_id == variant_id)
                    .and_then(|variant| variant.measurements.get(&criterion.metric).copied())
            };
            let variant_value = lookup(&criterion.variant);
            let baseline_value = lookup(&criterion.baseline_variant);
            let ratio = match (variant_value, baseline_value) {
                (Some(value), Some(baseline)) if baseline != 0.0 => Some(value / baseline),
                _ => None,
            };
            let (outcome, detail) = ratio.map_or_else(
                || {
                    let reason = match (variant_value, baseline_value) {
                        (_, None) => format!("no baseline value from {}", criterion.baseline_variant),
                        (_, Some(0.0)) => "the baseline value is zero".to_owned(),
                        _ => format!("no value from {}", criterion.variant),
                    };
                    (
                        EvalOutcome::NotMeasured,
                        format!(
                            "metric {} unavailable for comparison: {reason} (variant={variant_value:?}, baseline={baseline_value:?})",
                            criterion.metric
                        ),
                    )
                },
                |ratio| {
                    let within_max = criterion.max_ratio.is_none_or(|max| ratio <= max);
                    let within_min = criterion.min_ratio.is_none_or(|min| ratio >= min);
                    let bound = criterion.max_ratio.map_or_else(
                        || format!(">= {:.3}", criterion.min_ratio.unwrap_or_default()),
                        |max| format!("<= {max:.3}"),
                    );
                    (
                        if within_max && within_min {
                            EvalOutcome::Passed
                        } else {
                            EvalOutcome::Failed
                        },
                        format!(
                            "{} / {} {} = {ratio:.3} (expected {bound})",
                            criterion.variant, criterion.baseline_variant, criterion.metric
                        ),
                    )
                },
            );
            EvalComparisonResult {
                id: criterion.id.clone(),
                metric: criterion.metric.clone(),
                variant: criterion.variant.clone(),
                baseline_variant: criterion.baseline_variant.clone(),
                variant_value,
                baseline_value,
                ratio,
                passed: outcome == EvalOutcome::Passed,
                outcome: Some(outcome),
                required: criterion.required,
                detail,
            }
        })
        .collect()
}

fn run_case_variant(
    context: RunContext<'_>,
    case: &EvalCase,
    variant: &EvalVariant,
) -> Result<EvalCaseRunResult, EvalError> {
    let mut repetitions = Vec::new();
    for repetition in 1..=context.suite.run.repetitions {
        if !repetition::admits_repetition() {
            break;
        }
        let result = repetition::run(context, case, variant, repetition)?;
        let failed = !result.passed;
        repetitions.push(result);
        if failed && context.suite.run.fail_fast {
            break;
        }
    }
    Ok(EvalCaseRunResult {
        case_id: case.id.clone(),
        variant_id: variant.id.clone(),
        pass_rate: pass_rate(repetitions.iter().map(|rep| rep.passed)),
        repetitions,
    })
}

fn execute_variant(
    context: RunContext<'_>,
    case: &EvalCase,
    variant: &EvalVariant,
    repetition: u32,
    rep_dir: &Path,
    workspace: &Path,
) -> Result<ExecutionOutput, EvalError> {
    let suite = context.suite;
    match variant.executor {
        EvalExecutorKind::Command => {
            execute_command_variant(context, case, variant, repetition, rep_dir, workspace)
        }
        EvalExecutorKind::Agent => {
            execute_agent_variant(suite, case, variant, repetition, rep_dir, workspace)
        }
        EvalExecutorKind::DirectTool => {
            execute_direct_tool_variant(suite, case, variant, repetition, rep_dir, workspace)
        }
        EvalExecutorKind::Workflow => workflow::execute(suite, case, variant, rep_dir, workspace),
        EvalExecutorKind::Replay => {
            execute_replay_variant(suite, case, variant, repetition, rep_dir, workspace)
        }
    }
}

fn execute_command_variant(
    context: RunContext<'_>,
    case: &EvalCase,
    variant: &EvalVariant,
    repetition: u32,
    rep_dir: &Path,
    workspace: &Path,
) -> Result<ExecutionOutput, EvalError> {
    let suite = context.suite;
    let template = case
        .command
        .as_ref()
        .or(variant.command.as_ref())
        .ok_or_else(|| {
            EvalError::Validation(format!(
                "case {} and variant {} do not define a command",
                case.id, variant.id
            ))
        })?;
    let prompt = rendered_prompt(case, variant);
    let command = render_template(
        template, suite, case, variant, repetition, workspace, rep_dir, &prompt,
    );
    let stdout_path = rep_dir.join("stdout.log");
    let stderr_path = rep_dir.join("stderr.log");
    append_observation(
        rep_dir,
        &EvalObservation {
            unix_ms: unix_ms(),
            source: "command_started".into(),
            payload: serde_json::json!({"command": command}),
        },
    )?;
    let start = Instant::now();
    let mut process = shell_command(&command, rep_dir);
    process
        .current_dir(workspace)
        .envs(&variant.env)
        .envs(&case.env)
        .env("BCODE_EVAL_RUN_ID", context.run_id)
        .env("BCODE_EVAL_SUITE_ID", &suite.id)
        .env("BCODE_EVAL_CASE_ID", &case.id)
        .env("BCODE_EVAL_VARIANT_ID", &variant.id)
        .env("BCODE_EVAL_REPETITION", repetition.to_string())
        .env("BCODE_EVAL_WORKSPACE", workspace)
        .env("BCODE_EVAL_PROMPT", &prompt)
        .env("BCODE_EVAL_ARTIFACT_DIR", rep_dir)
        .env(
            "BCODE_EVAL_SUITE_DIR",
            suite
                .metadata
                .get("suite_dir")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
        );
    let policy = suite.run.resolved_timeout(case);
    let (exit_code, timed_out, stdout, stderr) = process::bounded_command_policy(
        process,
        budget_allowance(std::time::Duration::from_millis(policy.timeout_ms), false),
        policy.max_duration_ms.map(std::time::Duration::from_millis),
        policy.timeout_mode == bcode_eval_models::EvalTimeoutMode::Idle,
        rep_dir,
        "command",
    )?;
    fs::write(&stdout_path, &stdout)?;
    fs::write(&stderr_path, &stderr)?;
    let mut measurements = EvalMeasurementSet::new();
    measurements.insert(
        "command_wall_time_ms".into(),
        start.elapsed().as_millis() as f64,
    );
    measurements.insert("command.timed_out".into(), f64::from(timed_out));
    measurements.insert("stdout_bytes".into(), stdout.len() as f64);
    measurements.insert("stderr_bytes".into(), stderr.len() as f64);
    if let Some(code) = exit_code {
        measurements.insert("command_exit_code".into(), f64::from(code));
    }
    let artifacts = vec![
        EvalArtifactRef {
            kind: "stdout".into(),
            path: PathBuf::from("stdout.log"),
        },
        EvalArtifactRef {
            kind: "stderr".into(),
            path: PathBuf::from("stderr.log"),
        },
    ];
    append_observation(
        rep_dir,
        &EvalObservation {
            unix_ms: unix_ms(),
            source: "command_finished".into(),
            payload: serde_json::json!({"exit_code": exit_code, "timed_out":timed_out}),
        },
    )?;
    Ok(ExecutionOutput {
        outcome: match exit_code {
            _ if timed_out => EvalOutcome::TimedOut,
            Some(0) => EvalOutcome::Passed,
            _ => EvalOutcome::Failed,
        },
        exit_code,
        measurements,
        diagnostics: if timed_out {
            vec![EvalDiagnostic {
                severity: EvalDiagnosticSeverity::Error,
                message: "command deadline exceeded".into(),
            }]
        } else {
            diagnostic_if_failed(
                exit_code == Some(0),
                &format!("command exited with status {}", exit_code.unwrap_or(-1)),
            )
        },
        artifacts,
    })
}

#[derive(Debug)]
struct EnvVarGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set_path(key: &'static str, value: &Path) -> Self {
        let previous = std::env::var_os(key);
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, previous }
    }

    fn set_value(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(key);
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, previous }
    }

    fn remove(key: &'static str) -> Self {
        let previous = std::env::var_os(key);
        unsafe {
            std::env::remove_var(key);
        }
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        unsafe {
            if let Some(previous) = &self.previous {
                std::env::set_var(self.key, previous);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }
}

fn variant_artifact_dir(rep_dir: &Path) -> &Path {
    rep_dir.parent().and_then(Path::parent).unwrap_or(rep_dir)
}

fn agent_daemon_isolation_mode(variant: &EvalVariant) -> &str {
    variant
        .metadata
        .get("daemon_isolation")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("isolated")
}

/// The private directory of an isolated daemon's socket, removed when the isolation ends.
///
/// Only an empty directory is removed, so a daemon that still runs keeps its socket.
struct SocketDirectory(PathBuf);

impl Drop for SocketDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

struct AgentDaemonIsolation {
    _socket_directory: Option<SocketDirectory>,
    _environment: Vec<EnvVarGuard>,
    _state: Option<bcode_config::StateLocationGuard>,
    _config: Option<bcode_config::ConfigOverrideGuard>,
}

fn isolated_agent_socket_path(root: &Path, variant_dir: &Path) -> Result<PathBuf, EvalError> {
    // Resolve platform aliases (notably macOS /tmp) before strict IPC parent validation.
    // Resolution errors must not fall back to an unverified path.
    Ok(root
        .canonicalize()?
        .join(format!(
            "bcode-eval-{}-{:016x}",
            std::process::id(),
            stable_text_hash(&variant_dir.display().to_string())
        ))
        .join("daemon.sock"))
}

fn prepare_agent_daemon_isolation(
    variant: &EvalVariant,
    rep_dir: &Path,
) -> Result<AgentDaemonIsolation, EvalError> {
    if agent_daemon_isolation_mode(variant) == "shared" {
        if variant.config_toml.is_some() {
            return Err(EvalError::Validation(format!(
                "variant {} cannot apply config_toml to a shared daemon",
                variant.id
            )));
        }
        return Ok(AgentDaemonIsolation {
            _socket_directory: None,
            _environment: Vec::new(),
            _state: None,
            _config: None,
        });
    }
    let variant_dir = variant_artifact_dir(rep_dir);
    let auth_subscriptions = bcode_config::runtime_auth_subscriptions_path();
    let auth_vault = bcode_config::default_auth_vault_path();
    let state_dir = variant_dir.join("daemon-state");
    fs::create_dir_all(&state_dir)?;
    let socket_root = if Path::new("/tmp").exists() {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let socket = isolated_agent_socket_path(&socket_root, variant_dir)?;
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket.clone());
    let endpoint_value = bcode_ipc::endpoint_env_value(&endpoint)
        .map_err(|error| EvalError::Validation(error.to_string()))?;
    let mut guards = vec![
        EnvVarGuard::set_path("BCODE_STATE_DIR", &state_dir),
        EnvVarGuard::set_path(
            bcode_config::BCODE_SESSION_STORE_DIR_ENV,
            &state_dir.join("sessions"),
        ),
        EnvVarGuard::set_path("BCODE_AUTH_SUBSCRIPTIONS", &auth_subscriptions),
        EnvVarGuard::set_path("BCODE_AUTH_VAULT", &auth_vault),
        EnvVarGuard::set_path("BCODE_SOCKET", &socket),
        EnvVarGuard::set_value(bcode_ipc::BCODE_IPC_ENDPOINT_ENV, endpoint_value),
        EnvVarGuard::set_value(
            bcode_ipc::BCODE_IPC_ENDPOINT_NAMESPACE_ENV,
            bcode_ipc::daemon_namespace(),
        ),
    ];
    // The daemon starts the agent's commands, which inherit its environment.
    guards.extend(GIT_REPOSITORY_VARIABLES.map(EnvVarGuard::remove));
    guards.push(EnvVarGuard::set_path(GIT_CEILING, variant_dir));
    if let Some(config_toml) = &variant.config_toml {
        // The overlay reaches the spawned daemon through its environment only, so it never
        // touches declarative configuration files. Any overlay already present in the process
        // environment is merged below the variant's so variant settings win.
        let merged = std::env::var(bcode_config::BCODE_CONFIG_TOML_ENV)
            .ok()
            .filter(|existing| !existing.trim().is_empty())
            .map_or_else(
                || config_toml.clone(),
                |existing| format!("{existing}\n\n{config_toml}"),
            );
        guards.push(EnvVarGuard::set_value(
            bcode_config::BCODE_CONFIG_TOML_ENV,
            merged,
        ));
    }
    let location = bcode_config::resolve_state_location_set(
        &bcode_config::StateConfig::default(),
        &bcode_config::StateLocationSelection {
            root: Some(state_dir),
            profile: None,
        },
    )
    .map_err(|error| EvalError::Validation(error.to_string()))?;
    Ok(AgentDaemonIsolation {
        _socket_directory: socket
            .parent()
            .map(|directory| SocketDirectory(directory.to_path_buf())),
        _environment: guards,
        _state: Some(bcode_config::push_process_state_location(
            location.primary(),
        )),
        _config: variant
            .config_toml
            .as_deref()
            .map(bcode_config::push_process_inline_config_overlay)
            .transpose()
            .map_err(|error| EvalError::Validation(error.to_string()))?,
    })
}

/// A quoted TOML string, which also serves as a key.
///
/// The serializer may choose a multi-line string for a value, which is no valid key.
fn toml_string(value: &str) -> String {
    let mut quoted = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            control if control.is_control() => {
                quoted.push_str(&format!("\\u{:04X}", u32::from(control)));
            }
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

/// The agent id whose tool policy a variant restricts.
fn variant_agent_id(variant: &EvalVariant) -> &str {
    variant
        .metadata
        .get("agent_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("build")
}

/// Write the permissions overlay that restricts a variant's agent to `allowed_tools`.
///
/// Agent tool policy enables tools by exact ID and leaves unlisted tools at the host default, so
/// a restriction must name every other tool the daemon offers. `disabled` lists those tools; it
/// comes from the daemon's own report ([`reconcile_agent_policy_overlay`]), never from a fixed
/// inventory that new plugins would silently bypass.
fn write_agent_policy_overlay(
    variant: &EvalVariant,
    rep_dir: &Path,
    disabled: &std::collections::BTreeSet<String>,
) -> Result<Option<PathBuf>, EvalError> {
    if variant.allowed_tools.is_empty() {
        return Ok(None);
    }
    let variant_dir = variant_artifact_dir(rep_dir);
    fs::create_dir_all(variant_dir)?;
    let path = variant_dir.join("permissions.toml");
    let state = agent_policy_state(variant_agent_id(variant), &variant.allowed_tools, disabled)?;
    fs::write(&path, state)?;
    Ok(Some(path))
}

/// A permissions state file that gives `agent_id` the allowed tools and takes the disabled ones.
fn agent_policy_state<'a>(
    agent_id: &str,
    allowed: impl IntoIterator<Item = &'a String>,
    disabled: &std::collections::BTreeSet<String>,
) -> Result<String, EvalError> {
    let mut tools = toml::Table::new();
    tools.extend(disabled.iter().map(|tool| (tool.clone(), false.into())));
    tools.extend(allowed.into_iter().map(|tool| (tool.clone(), true.into())));
    let any = |action: &str| toml::Table::from_iter([("*".to_owned(), action.into())]);
    let permission = toml::Table::from_iter([
        ("command".to_owned(), any("ask").into()),
        ("read".to_owned(), any("allow").into()),
        ("write".to_owned(), any("ask").into()),
        ("edit".to_owned(), any("ask").into()),
    ]);
    let agent = toml::Table::from_iter([
        ("tools".to_owned(), tools.into()),
        ("permission".to_owned(), permission.into()),
    ]);
    let agents = toml::Table::from_iter([(agent_id.to_owned(), agent.into())]);
    let state = toml::Table::from_iter([("agent".to_owned(), agents.into())]);
    toml::to_string(&state).map_err(|error| EvalError::Validation(error.to_string()))
}

/// The tools the running daemon enables for a variant's agent.
///
/// The daemon's policy status covers its two built-in agents only. For any other agent this asks
/// the plugin that owns the agent profiles, as the daemon does for a session's turn.
async fn enabled_agent_tools(
    client: &bcode_client::BcodeClient,
    variant: &EvalVariant,
) -> Result<std::collections::BTreeSet<String>, EvalError> {
    let agent_id = variant_agent_id(variant);
    if matches!(agent_id, "build" | "plan") {
        let status = client
            .agent_policy_status()
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        let enabled = if agent_id == "plan" {
            status.plan_enabled_tools
        } else {
            status.build_enabled_tools
        };
        return Ok(enabled.into_iter().collect());
    }
    let services = client
        .plugin_services()
        .await
        .map_err(|error| EvalError::Client(error.to_string()))?;
    let provider = services
        .into_iter()
        .find(|service| service.interface_id == AgentContextEndpoint::INTERFACE_ID.as_str())
        .ok_or_else(|| EvalError::Client("no loaded plugin provides agent profiles".into()))?;
    let context = call_plugin_endpoint::<AgentContextEndpoint>(
        client,
        &provider.plugin_id,
        &bcode_agent_profile::contract::client::AgentContextRequest {
            request: bcode_agent_profile::AgentContextRequest {
                session_id: bcode_session_models::SessionId::new().into(),
                agent_id: agent_id.to_owned(),
                available_tools: Vec::new(),
                available_tools_authoritative: false,
                effective_config_toml: None,
                claimed_tools: Vec::new(),
                claimed_mutating_tools: Vec::new(),
            },
        },
    )
    .await?;
    context
        .enabled_tools
        .map(|tools| tools.into_iter().collect())
        .ok_or_else(|| {
            EvalError::Client(format!(
                "the daemon does not report which tools agent {agent_id} has"
            ))
        })
}

/// Call endpoint `E` of a plugin's service through its checked frames.
async fn call_plugin_endpoint<E: TypedServiceEndpoint>(
    client: &bcode_client::BcodeClient,
    plugin_id: &str,
    request: &E::Request,
) -> Result<E::Response, EvalError> {
    let operation = E::OPERATION.as_str().to_owned();
    let payload = bcode_plugin_sdk::endpoint_request_payload::<E>(request)
        .map_err(|error| EvalError::Client(format!("{plugin_id} {operation}: {error}")))?;
    let response = client
        .invoke_plugin_service(
            plugin_id.to_owned(),
            E::INTERFACE_ID.as_str().to_owned(),
            operation.clone(),
            payload,
        )
        .await
        .map_err(|error| EvalError::Client(format!("{plugin_id} {operation}: {error}")))?;
    if let Some(error) = response.error {
        return Err(EvalError::Client(format!(
            "{plugin_id} {operation}: {} ({})",
            error.message, error.code
        )));
    }
    bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response.payload)
        .map_err(|error| EvalError::Client(format!("{plugin_id} {operation} response: {error}")))
}

/// Make the running daemon enable exactly `allowed_tools` for the variant's agent.
///
/// Tools the daemon enables beyond the allowlist are disabled in the overlay and an isolated
/// daemon is restarted to load it. A variant whose tool set still differs fails setup: running
/// it would measure a different tool surface than the suite declares.
///
/// # Errors
///
/// Returns a validation error naming the missing and extra tools when the daemon cannot be made
/// to enable exactly the allowed tools, and client errors from status or restart.
async fn reconcile_agent_policy_overlay(
    client: &bcode_client::BcodeClient,
    variant: &EvalVariant,
    rep_dir: &Path,
    timeout: Duration,
) -> Result<(), EvalError> {
    if variant.allowed_tools.is_empty() {
        return Ok(());
    }
    let allowed = variant
        .allowed_tools
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    let mut enabled = enabled_agent_tools(client, variant).await?;
    let extra = enabled
        .difference(&allowed)
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    if !extra.is_empty() && agent_daemon_isolation_mode(variant) != "shared" {
        write_agent_policy_overlay(variant, rep_dir, &extra)?;
        client.release_idle_connections();
        let stopped = agent_cleanup::stop_idle(timeout).await;
        if !stopped.execution_release_verified() {
            return Err(EvalError::Client(
                "idle daemon stop for the agent tool policy was not verified".into(),
            ));
        }
        client.ensure_daemon_available().await.map_err(|error| {
            EvalError::Client(format!("daemon restart for the agent tool policy: {error}"))
        })?;
        enabled = enabled_agent_tools(client, variant).await?;
    }
    if enabled == allowed {
        return Ok(());
    }
    Err(EvalError::Validation(format!(
        "variant {} restricts agent {} to {:?}, but the daemon enables {:?} (missing {:?}, extra {:?})",
        variant.id,
        variant_agent_id(variant),
        allowed,
        enabled,
        allowed.difference(&enabled).collect::<Vec<_>>(),
        enabled.difference(&allowed).collect::<Vec<_>>(),
    )))
}

fn direct_tool_preparation_request(
    invocation_id: &str,
    tool_name: &str,
    arguments: &serde_json::Value,
    workspace: &Path,
    artifact_root: &Path,
    workspace_id: &str,
) -> Result<bcode_tool::ToolPreparationRequest, EvalError> {
    if !workspace.is_absolute() || !artifact_root.is_absolute() {
        return Err(EvalError::Validation(
            "direct-tool workspace and artifact root must be absolute".to_owned(),
        ));
    }
    Ok(bcode_tool::ToolPreparationRequest {
        invocation: bcode_tool::ToolInvocationDescriptor {
            invocation_id: invocation_id.to_owned(),
            tool_name: tool_name.to_owned(),
            arguments: arguments.clone(),
        },
        host_context: vec![
            bcode_tool::ToolHostContextEntry {
                schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
                schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
                payload: serde_json::json!({
                    "working_directory": workspace,
                    "workspace_id": workspace_id,
                }),
            },
            bcode_tool::ToolHostContextEntry {
                schema: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA.to_owned(),
                schema_version: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
                payload: serde_json::json!({"root": artifact_root}),
            },
        ],
    })
}

fn decode_plugin_service_payload<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    operation: &str,
    response: bcode_ipc::PluginServiceResponse,
) -> Result<E::Response, EvalError> {
    bcode_plugin_sdk::decode_endpoint_response::<E>(&response.into()).map_err(|error| {
        EvalError::Client(format!(
            "{operation} failed ({}): {}",
            error.code, error.message
        ))
    })
}

/// The tool contract request frame for `request`, ready for a daemon plugin call.
fn tool_frame(
    request: bmux_plugin_sdk::Result<bcode_plugin_sdk::ServiceRequest>,
) -> Result<bcode_plugin_sdk::ServiceRequest, EvalError> {
    request.map_err(|error| EvalError::Client(error.to_string()))
}

fn execute_direct_tool_variant(
    suite: &EvalSuite,
    case: &EvalCase,
    variant: &EvalVariant,
    repetition: u32,
    rep_dir: &Path,
    workspace: &Path,
) -> Result<ExecutionOutput, EvalError> {
    let config = case
        .direct_tool
        .as_ref()
        .or(variant.direct_tool.as_ref())
        .ok_or_else(|| {
            EvalError::Validation(format!(
                "direct_tool executor requires direct_tool config for case {} or variant {}",
                case.id, variant.id
            ))
        })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let client = bcode_client::BcodeClient::default_endpoint();
        client
            .ensure_daemon_available()
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        let tool_call_id = format!("eval-{}-{}-{}", suite.id, case.id, variant.id);
        let plugin_id = if let Some(plugin_id) = &config.plugin_id {
            plugin_id.clone()
        } else {
            resolve_tool_plugin_id(&client, &config.tool_name).await?
        };
        let preparation = direct_tool_preparation_request(
            &tool_call_id,
            &config.tool_name,
            &config.arguments,
            workspace,
            rep_dir,
            &format!("eval:{}:{}:{}:{repetition}", suite.id, case.id, variant.id),
        )?;
        let preparation_start = Instant::now();
        let frame = tool_frame(bcode_plugin_sdk::tool_service::prepare_tool_request(
            preparation,
        ))?;
        let prepared = client
            .invoke_plugin_service(
                plugin_id.clone(),
                frame.interface_id,
                frame.operation,
                frame.payload,
            )
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        let prepared = decode_plugin_service_payload::<
            bcode_tool::contract::client::PrepareToolEndpoint,
        >("tool preparation", prepared)?;
        let request = bcode_tool::ToolInvocationRequest {
            tool_call_id,
            name: config.tool_name.clone(),
            arguments: config.arguments.clone(),
            preparation_descriptor: prepared.descriptor,
        };
        let frame = tool_frame(bcode_plugin_sdk::tool_service::invoke_tool_request(request))?;
        let start = Instant::now();
        let response = client
            .invoke_plugin_service(
                plugin_id,
                frame.interface_id,
                frame.operation,
                frame.payload,
            )
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        let tool_response = decode_plugin_service_payload::<
            bcode_tool::contract::client::InvokeToolEndpoint,
        >("tool invocation", response)?;
        let response = serde_json::to_vec(&tool_response)?;
        let stdout_path = rep_dir.join("direct-tool-response.json");
        let mut measurements = EvalMeasurementSet::new();
        measurements.insert(
            "direct_tool_preparation_ms".into(),
            preparation_start.elapsed().as_secs_f64() * 1000.0,
        );
        measurements.insert(
            "direct_tool_wall_time_ms".into(),
            start.elapsed().as_secs_f64() * 1000.0,
        );
        measurements.insert("direct_tool_response_bytes".into(), response.len() as f64);
        fs::write(&stdout_path, &response)?;
        measurements.insert(
            "tool_output_bytes".into(),
            tool_response.output.len() as f64,
        );
        let is_error = tool_response.is_error;
        let diagnostics = if is_error {
            vec![EvalDiagnostic {
                severity: EvalDiagnosticSeverity::Error,
                message: tool_response.output,
            }]
        } else {
            Vec::new()
        };
        Ok(ExecutionOutput {
            outcome: if is_error {
                EvalOutcome::Failed
            } else {
                EvalOutcome::Passed
            },
            exit_code: Some(i32::from(is_error)),
            measurements,
            diagnostics,
            artifacts: vec![EvalArtifactRef {
                kind: "direct_tool_response".into(),
                path: PathBuf::from("direct-tool-response.json"),
            }],
        })
    })
}

async fn resolve_tool_plugin_id(
    client: &bcode_client::BcodeClient,
    tool_name: &str,
) -> Result<String, EvalError> {
    let services = client
        .plugin_services()
        .await
        .map_err(|error| EvalError::Client(error.to_string()))?;
    let mut matches = Vec::new();
    for service in services
        .into_iter()
        .filter(|service| service.interface_id == bcode_tool::contract::INTERFACE_ID_STR)
    {
        let frame = tool_frame(bcode_plugin_sdk::tool_service::list_tools_request())?;
        let response = client
            .invoke_plugin_service(
                service.plugin_id.clone(),
                frame.interface_id,
                frame.operation,
                frame.payload,
            )
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        if response.error.is_some() {
            continue;
        }
        let list = decode_plugin_service_payload::<bcode_tool::contract::client::ListToolsEndpoint>(
            "tool discovery",
            response,
        )?;
        if list.tools.iter().any(|tool| tool.name == tool_name) {
            matches.push(service.plugin_id);
        }
    }
    match matches.as_slice() {
        [plugin_id] => Ok(plugin_id.clone()),
        [] => Err(EvalError::Validation(format!(
            "no loaded tool provider exposes tool {tool_name:?}"
        ))),
        many => Err(EvalError::Validation(format!(
            "multiple tool providers expose tool {tool_name:?}: {many:?}; set direct_tool.plugin_id"
        ))),
    }
}

fn execute_replay_variant(
    suite: &EvalSuite,
    case: &EvalCase,
    variant: &EvalVariant,
    _repetition: u32,
    rep_dir: &Path,
    _workspace: &Path,
) -> Result<ExecutionOutput, EvalError> {
    let config = case
        .replay
        .as_ref()
        .or(variant.replay.as_ref())
        .ok_or_else(|| {
            EvalError::Validation(format!(
                "replay executor requires replay config for case {} or variant {}",
                case.id, variant.id
            ))
        })?;
    let suite_dir = suite
        .metadata
        .get("suite_dir")
        .and_then(serde_json::Value::as_str)
        .map_or_else(PathBuf::new, PathBuf::from);
    let transcript_path = if config.transcript.is_absolute() {
        config.transcript.clone()
    } else {
        suite_dir.join(&config.transcript)
    };
    let text = fs::read_to_string(&transcript_path)?;
    let mut events = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        events.push(serde_json::from_str::<bcode_session_models::SessionEvent>(
            line,
        )?);
    }
    let copied = rep_dir.join("transcript.jsonl");
    fs::write(&copied, text)?;
    let mut telemetry = session_telemetry(&events);
    let outcome = if telemetry.timed_out {
        // Nothing runs into a limit here: the recording itself lacks the end of its turn.
        telemetry.diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Error,
            message: "the transcript has no finished model turn".into(),
        });
        EvalOutcome::Failed
    } else {
        telemetry.turn_outcome
    };
    Ok(ExecutionOutput {
        outcome,
        exit_code: Some(i32::from(outcome != EvalOutcome::Passed)),
        measurements: telemetry.measurements,
        diagnostics: telemetry.diagnostics,
        artifacts: vec![EvalArtifactRef {
            kind: "replay_transcript".into(),
            path: PathBuf::from("transcript.jsonl"),
        }],
    })
}

fn execute_agent_variant(
    suite: &EvalSuite,
    case: &EvalCase,
    variant: &EvalVariant,
    repetition: u32,
    rep_dir: &Path,
    workspace: &Path,
) -> Result<ExecutionOutput, EvalError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(execute_agent_variant_async(
        suite, case, variant, repetition, rep_dir, workspace,
    ))
}

async fn execute_agent_variant_async(
    suite: &EvalSuite,
    case: &EvalCase,
    variant: &EvalVariant,
    repetition: u32,
    rep_dir: &Path,
    workspace: &Path,
) -> Result<ExecutionOutput, EvalError> {
    let prompt = rendered_prompt(case, variant);
    let _daemon_env = prepare_agent_daemon_isolation(variant, rep_dir)?;
    let policy_overlay =
        write_agent_policy_overlay(variant, rep_dir, &std::collections::BTreeSet::new())?;
    let _policy_env = policy_overlay
        .as_ref()
        .map(|path| EnvVarGuard::set_path("BCODE_PERMISSIONS_STATE", path));
    let _config_guard = variant.profile.as_deref().map(|profile| {
        bcode_config::push_process_config_overrides(
            bcode_config::ConfigLoadOverrides::from_env_with_cli(
                None,
                Some(bcode_config::model_profile_override_toml(profile)),
            ),
        )
    });
    let client = bcode_client::BcodeClient::default_endpoint();
    progress(format!(
        "agent setup: variant={} case={} rep={} ensuring daemon",
        variant.id, case.id, repetition
    ));
    let mut cleanup_session = None;
    let execution: Result<ExecutionOutput, EvalError> = async {
        client
            .ensure_daemon_available()
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        reconcile_agent_policy_overlay(
            &client,
            variant,
            rep_dir,
            std::time::Duration::from_millis(case.timeout_ms.unwrap_or(suite.run.timeout_ms)),
        )
        .await?;
        progress(format!(
            "agent setup: variant={} case={} rep={} creating session",
            variant.id, case.id, repetition
        ));
        let session = client
            .create_session_in_working_directory(
                Some(format!("eval:{}:{}:{}", suite.id, case.id, variant.id)),
                workspace.to_path_buf(),
            )
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        cleanup_session = Some(session.id);
        if let Some(agent_id) = variant
            .metadata
            .get("agent_id")
            .and_then(serde_json::Value::as_str)
        {
            client
                .set_session_agent(session.id, agent_id.to_string())
                .await
                .map_err(|error| EvalError::Client(error.to_string()))?;
        }
        if let Some(model) = &variant.model {
            let current = client
                .session_model_status(session.id)
                .await
                .map_err(|error| EvalError::Client(error.to_string()))?;
            client
                .set_session_model(session.id, current.provider_plugin_id, model.clone())
                .await
                .map_err(|error| EvalError::Client(error.to_string()))?;
        }
        let start_sequence = latest_session_sequence(&client, session.id).await?;
        append_observation(
            rep_dir,
            &EvalObservation {
                unix_ms: unix_ms(),
                source: "agent_session_started".into(),
                payload: serde_json::json!({
                    "session_id": session.id,
                    "start_sequence": start_sequence,
                    "repetition": repetition,
                    "allowed_tools": variant.allowed_tools,
                }),
            },
        )?;
        let mut xray =
            xray_capture::SessionCapture::start(&session.id.to_string(), rep_dir, &client);
        let start = Instant::now();
        progress(format!(
            "agent turn: variant={} case={} rep={} session={} sending prompt",
            variant.id, case.id, repetition, session.id
        ));
        client
            .send_user_message(session.id, prompt, bcode_ipc::PromptPlacement::FollowUp)
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        let timeout =
            std::time::Duration::from_millis(case.timeout_ms.unwrap_or(suite.run.timeout_ms));
        let events = wait_for_agent_turn(
            &client,
            session.id,
            start_sequence,
            timeout,
            variant,
            rep_dir,
            Some(suite.run.resolved_timeout(case)),
        )
        .await?;
        let execution_elapsed = start.elapsed();
        let transcript_path = rep_dir.join("transcript.jsonl");
        let tool_calls_path = rep_dir.join("tool-calls.jsonl");
        trace_exports::export(&client, &transcript_path, &events).await?;
        let receipts =
            serde_json::from_slice(&fs::read(transcript_path.with_extension("captures.json"))?)?;
        let capture_summary = introspection::summary_with_exports(&events, &receipts);
        write_session_events_jsonl(&transcript_path, &events)?;
        write_tool_calls_jsonl(&tool_calls_path, &events)?;
        let telemetry = session_telemetry(&events);
        let mut measurements = telemetry.measurements;
        measurements.insert(
            "agent_wall_time_ms".into(),
            execution_elapsed.as_millis() as f64,
        );
        measurements.insert(
            "eval.capture_complete".into(),
            f64::from(capture_summary["complete_model_inputs_exported"] == true),
        );
        add_cost_estimates(variant, &mut measurements);
        let mut diagnostics = telemetry.diagnostics;
        if telemetry.timed_out {
            diagnostics.push(EvalDiagnostic {
                severity: EvalDiagnosticSeverity::Error,
                message: "agent turn timed out before ModelTurnFinished".into(),
            });
        }
        let mut artifacts = vec![
            EvalArtifactRef {
                kind: "transcript".into(),
                path: PathBuf::from("transcript.jsonl"),
            },
            EvalArtifactRef {
                kind: "tool_calls".into(),
                path: PathBuf::from("tool-calls.jsonl"),
            },
        ];
        let mut follow_up_timed_out = false;
        let mut follow_up_outcome = EvalOutcome::Passed;
        if let Some(follow_up) = &variant.follow_up
            && !telemetry.timed_out
        {
            if follow_up.restart_daemon
                && let Some(capture) = xray.as_mut()
            {
                capture.before_restart();
            }
            let outcome = run_agent_follow_up(AgentFollowUpInput {
                client: &client,
                case,
                variant,
                repetition,
                rep_dir,
                session_id: session.id,
                follow_up,
                timeout,
                xray: xray.as_mut(),
                timeout_policy: suite.run.resolved_timeout(case),
            })
            .await?;
            follow_up_timed_out = outcome.timed_out;
            follow_up_outcome = outcome.turn_outcome;
            measurements.extend(outcome.measurements);
            diagnostics.extend(outcome.diagnostics);
            artifacts.push(EvalArtifactRef {
                kind: "follow_up_transcript".into(),
                path: PathBuf::from("follow-up-transcript.jsonl"),
            });
        }
        append_observation(
            rep_dir,
            &EvalObservation {
                unix_ms: unix_ms(),
                source: "agent_session_finished".into(),
                payload: serde_json::json!({
                    "session_id": session.id,
                    "event_count": events.len(),
                    "timed_out": telemetry.timed_out,
                    "follow_up_timed_out": follow_up_timed_out,
                }),
            },
        )?;
        let xray_evidence = xray.and_then(xray_capture::SessionCapture::finish);
        if let Some(evidence) = xray_evidence {
            measurements.insert(
                "eval.xray.evidence_complete".into(),
                f64::from(evidence.evidence_complete),
            );
            measurements.insert(
                "eval.xray.delivery_complete".into(),
                f64::from(evidence.delivery_complete),
            );
            measurements.insert(
                "eval.xray.payloads_complete".into(),
                f64::from(evidence.payloads_complete),
            );
            artifacts.push(EvalArtifactRef {
                kind: "xray_evidence".into(),
                path: "xray-evidence.json".into(),
            });
            if evidence.ready_before_submission {
                artifacts.push(EvalArtifactRef {
                    kind: "xray_recording".into(),
                    path: "xray/manifest.json".into(),
                });
            }
            if !evidence.evidence_complete {
                diagnostics.push(EvalDiagnostic {
                    severity: EvalDiagnosticSeverity::Warning,
                    message:
                        "X-ray evidence incomplete; task result and canonical telemetry unchanged"
                            .into(),
                });
            }
        }
        let timed_out = telemetry.timed_out || follow_up_timed_out;
        let outcome = if timed_out {
            EvalOutcome::TimedOut
        } else if telemetry.turn_outcome == EvalOutcome::Passed {
            follow_up_outcome
        } else {
            telemetry.turn_outcome
        };
        Ok(ExecutionOutput {
            outcome,
            exit_code: Some(match outcome {
                EvalOutcome::Passed => 0,
                EvalOutcome::TimedOut => 124,
                _ => 1,
            }),
            measurements,
            diagnostics,
            artifacts,
        })
    }
    .await;
    client.release_idle_connections();
    let cleanup = agent_cleanup::cleanup(
        cleanup_session,
        agent_daemon_isolation_mode(variant) != "shared",
    )
    .await;
    let persisted = write_json(rep_dir.join("agent-cleanup.json"), &cleanup);
    match execution {
        Ok(mut output) => {
            if cleanup.failure.is_some() || persisted.is_err() {
                output.diagnostics.push(EvalDiagnostic {
                    severity: EvalDiagnosticSeverity::Error,
                    message: "agent cleanup incomplete; observed execution outcome preserved"
                        .into(),
                });
            }
            output.artifacts.push(EvalArtifactRef {
                kind: "agent_cleanup".into(),
                path: PathBuf::from("agent-cleanup.json"),
            });
            Ok(output)
        }
        Err(error) => Err(error),
    }
}

struct AgentFollowUpInput<'a> {
    client: &'a bcode_client::BcodeClient,
    case: &'a EvalCase,
    variant: &'a EvalVariant,
    repetition: u32,
    rep_dir: &'a Path,
    session_id: bcode_session_models::SessionId,
    follow_up: &'a bcode_eval_models::EvalFollowUpConfig,
    timeout: std::time::Duration,
    xray: Option<&'a mut xray_capture::SessionCapture>,
    timeout_policy: bcode_eval_models::EvalResolvedTimeout,
}

struct AgentFollowUpOutcome {
    measurements: EvalMeasurementSet,
    diagnostics: Vec<EvalDiagnostic>,
    timed_out: bool,
    turn_outcome: EvalOutcome,
}

/// Send the variant's follow-up prompt on the same session, optionally restarting the isolated
/// daemon first so the turn exercises session resume through normal client boundaries.
async fn run_agent_follow_up(
    input: AgentFollowUpInput<'_>,
) -> Result<AgentFollowUpOutcome, EvalError> {
    let AgentFollowUpInput {
        client,
        case,
        variant,
        repetition,
        rep_dir,
        session_id,
        follow_up,
        timeout,
        timeout_policy,
        mut xray,
    } = input;
    let mut diagnostics = Vec::new();
    if follow_up.restart_daemon {
        progress(format!(
            "agent follow-up: variant={} case={} rep={} restarting isolated daemon",
            variant.id, case.id, repetition
        ));
        client.release_idle_connections();
        let stopped = agent_cleanup::stop_idle(timeout).await;
        write_json(rep_dir.join("follow-up-stop.json"), &stopped)?;
        if !stopped.execution_release_verified() {
            return Err(EvalError::Client(
                "idle daemon stop before follow-up was not verified".into(),
            ));
        }
        client.ensure_daemon_available().await.map_err(|error| {
            EvalError::Client(format!("daemon restart before follow-up: {error}"))
        })?;
        if let Some(capture) = xray.as_mut() {
            capture.after_restart(client);
        }
        append_observation(
            rep_dir,
            &EvalObservation {
                unix_ms: unix_ms(),
                source: "agent_daemon_restarted".into(),
                payload: serde_json::json!({ "session_id": session_id }),
            },
        )?;
    }
    let start_sequence = latest_session_sequence(client, session_id).await?;
    let start = Instant::now();
    progress(format!(
        "agent follow-up: variant={} case={} rep={} session={session_id} sending prompt",
        variant.id, case.id, repetition
    ));
    client
        .send_user_message(
            session_id,
            follow_up.prompt.clone(),
            bcode_ipc::PromptPlacement::FollowUp,
        )
        .await
        .map_err(|error| EvalError::Client(error.to_string()))?;
    let events = wait_for_agent_turn(
        client,
        session_id,
        start_sequence,
        timeout,
        variant,
        rep_dir,
        Some(timeout_policy),
    )
    .await?;
    trace_exports::export(client, &rep_dir.join("follow-up-transcript.jsonl"), &events).await?;
    write_session_events_jsonl(&rep_dir.join("follow-up-transcript.jsonl"), &events)?;
    let telemetry = session_telemetry(&events);
    let mut measurements = telemetry
        .measurements
        .into_iter()
        .map(|(key, value)| (format!("follow_up.{key}"), value))
        .collect::<EvalMeasurementSet>();
    measurements.insert(
        "follow_up.agent_wall_time_ms".into(),
        start.elapsed().as_millis() as f64,
    );
    measurements.insert(
        "follow_up.daemon_restarted".into(),
        if follow_up.restart_daemon { 1.0 } else { 0.0 },
    );
    diagnostics.extend(
        telemetry
            .diagnostics
            .into_iter()
            .map(|diagnostic| EvalDiagnostic {
                severity: diagnostic.severity,
                message: format!("follow-up: {}", diagnostic.message),
            }),
    );
    if telemetry.timed_out {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Error,
            message: "follow-up turn timed out before ModelTurnFinished".into(),
        });
    }
    Ok(AgentFollowUpOutcome {
        measurements,
        diagnostics,
        timed_out: telemetry.timed_out,
        turn_outcome: telemetry.turn_outcome,
    })
}

async fn latest_session_sequence(
    client: &bcode_client::BcodeClient,
    session_id: bcode_session_models::SessionId,
) -> Result<u64, EvalError> {
    let page = client
        .session_history_page(
            session_id,
            bcode_session_models::SessionHistoryQuery {
                cursor: None,
                limit: 1,
                direction: bcode_session_models::SessionHistoryDirection::Backward,
            },
        )
        .await
        .map_err(|error| EvalError::Client(error.to_string()))?;
    Ok(page.events.first().map_or(0, |event| event.sequence))
}

async fn wait_for_agent_turn(
    client: &bcode_client::BcodeClient,
    session_id: bcode_session_models::SessionId,
    start_sequence: u64,
    timeout: std::time::Duration,
    variant: &EvalVariant,
    rep_dir: &Path,
    timeout_policy: Option<bcode_eval_models::EvalResolvedTimeout>,
) -> Result<Vec<bcode_session_models::SessionEvent>, EvalError> {
    let start = Instant::now();
    let policy = timeout_policy.unwrap_or_else(|| bcode_eval_models::EvalResolvedTimeout {
        timeout_mode: bcode_eval_models::EvalTimeoutMode::WallClock,
        timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        max_duration_ms: None,
    });
    let idle = policy.timeout_mode == bcode_eval_models::EvalTimeoutMode::Idle;
    let mut idle_since = Instant::now();
    let mut progress_snapshot = BTreeMap::new();
    let mut cursor = Some(bcode_session_models::SessionHistoryCursor {
        sequence: start_sequence,
    });
    let mut events = Vec::new();
    let mut saw_turn_started = false;
    let mut last_progress = Instant::now();
    loop {
        let page = client
            .session_history_page(
                session_id,
                bcode_session_models::SessionHistoryQuery {
                    cursor,
                    limit: 500,
                    direction: bcode_session_models::SessionHistoryDirection::Forward,
                },
            )
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        for event in page.events {
            cursor = Some(bcode_session_models::SessionHistoryCursor {
                sequence: event.sequence,
            });
            match &event.kind {
                bcode_session_models::SessionEventKind::ModelTurnStarted { .. } => {
                    saw_turn_started = true;
                }
                bcode_session_models::SessionEventKind::ModelTurnFinished { .. }
                    if saw_turn_started =>
                {
                    events.push(event);
                    return Ok(events);
                }
                _ => {}
            }
            events.push(event);
        }
        if last_progress.elapsed() >= std::time::Duration::from_secs(10) {
            progress(format!(
                "agent turn waiting: variant={} session={} elapsed={}s events={} saw_turn_started={}",
                variant.id,
                session_id,
                start.elapsed().as_secs(),
                events.len(),
                saw_turn_started
            ));
            last_progress = Instant::now();
        }
        if idle {
            agent_progress::observe(
                client,
                session_id,
                &mut progress_snapshot,
                &mut idle_since,
                std::time::Duration::from_secs(15),
                std::time::Duration::from_secs(30),
            )
            .await?;
        }
        if (if idle {
            idle_since.elapsed()
        } else {
            start.elapsed()
        }) >= timeout
            || policy
                .max_duration_ms
                .is_some_and(|limit| start.elapsed() >= std::time::Duration::from_millis(limit))
        {
            let cancelled = client
                .cancel_session_turn(session_id)
                .await
                .map_err(|error| EvalError::Client(error.to_string()))?;
            append_observation(
                rep_dir,
                &EvalObservation {
                    unix_ms: unix_ms(),
                    source: "agent_turn_timeout_cancel".into(),
                    payload: serde_json::json!({"cancelled": cancelled}),
                },
            )?;
            return Ok(events);
        }
        handle_eval_permissions(client, variant, rep_dir).await?;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

async fn handle_eval_permissions(
    client: &bcode_client::BcodeClient,
    variant: &EvalVariant,
    rep_dir: &Path,
) -> Result<(), EvalError> {
    let mode = variant
        .metadata
        .get("permission_mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("fail");
    let permissions = client
        .list_permissions()
        .await
        .map_err(|error| EvalError::Client(error.to_string()))?;
    if permissions.is_empty() {
        return Ok(());
    }
    append_observation(
        rep_dir,
        &EvalObservation {
            unix_ms: unix_ms(),
            source: "agent_permission_checkpoint".into(),
            payload: serde_json::to_value(&permissions)?,
        },
    )?;
    match mode {
        "approve" => {
            for permission in permissions {
                client
                    .resolve_permission(permission.permission_id, true)
                    .await
                    .map_err(|error| EvalError::Client(error.to_string()))?;
            }
        }
        "deny" => {
            for permission in permissions {
                client
                    .resolve_permission(permission.permission_id, false)
                    .await
                    .map_err(|error| EvalError::Client(error.to_string()))?;
            }
        }
        "fail" => {
            return Err(EvalError::Validation(format!(
                "agent variant {} hit {} permission prompt(s); set metadata.permission_mode to approve or deny for unattended runs",
                variant.id,
                permissions.len()
            )));
        }
        other => {
            return Err(EvalError::Validation(format!(
                "unknown permission_mode {other:?}; expected fail, approve, or deny"
            )));
        }
    }
    Ok(())
}

fn write_session_events_jsonl(
    path: &Path,
    events: &[bcode_session_models::SessionEvent],
) -> Result<(), EvalError> {
    introspection::write(&path.with_extension("introspection.jsonl"), events)?;
    let receipts_path = path.with_extension("captures.json");
    let receipts = match std::fs::read(&receipts_path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!([]),
        Err(error) => return Err(error.into()),
    };
    write_json(
        path.with_extension("introspection.json"),
        &introspection::summary_with_exports(events, &receipts),
    )?;
    let mut file = File::create(path)?;
    for event in events {
        writeln!(file, "{}", serde_json::to_string(event)?)?;
    }
    Ok(())
}

fn write_tool_calls_jsonl(
    path: &Path,
    events: &[bcode_session_models::SessionEvent],
) -> Result<(), EvalError> {
    let mut file = File::create(path)?;
    for event in events {
        if matches!(
            event.kind,
            bcode_session_models::SessionEventKind::ToolCallRequested { .. }
                | bcode_session_models::SessionEventKind::PositionedToolCallRequested { .. }
                | bcode_session_models::SessionEventKind::ToolInvocationResultRecorded { .. }
                | bcode_session_models::SessionEventKind::PermissionRequested { .. }
                | bcode_session_models::SessionEventKind::PermissionResolved { .. }
        ) {
            writeln!(file, "{}", serde_json::to_string(event)?)?;
        }
    }
    Ok(())
}

#[derive(Debug)]
struct SessionTelemetry {
    measurements: EvalMeasurementSet,
    diagnostics: Vec<EvalDiagnostic>,
    /// No model turn finished while the events were collected.
    timed_out: bool,
    /// What the last finished model turn came to; timed out without one.
    turn_outcome: EvalOutcome,
}

fn add_cost_estimates(variant: &EvalVariant, measurements: &mut EvalMeasurementSet) {
    // Without reported tokens there is no estimate, rather than one of zero.
    let mut total = Some(0.0);
    for (rate, tokens, cost) in [
        (
            "input_cost_per_million_tokens",
            "input_tokens",
            "estimated_input_cost",
        ),
        (
            "output_cost_per_million_tokens",
            "output_tokens",
            "estimated_output_cost",
        ),
    ] {
        let Some(rate) = variant
            .metadata
            .get(rate)
            .and_then(serde_json::Value::as_f64)
        else {
            continue;
        };
        let estimate = measurements
            .get(tokens)
            .map(|tokens| tokens / 1_000_000.0 * rate);
        if let Some(estimate) = estimate {
            measurements.insert(cost.into(), estimate);
        }
        total = total.zip(estimate).map(|(total, cost)| total + cost);
    }
    if let Some(total) = total.filter(|total| *total > 0.0) {
        measurements.insert("estimated_total_cost".into(), total);
    }
}

/// Reads one token figure of a usage observation, if the provider reported it.
type TokenCount = fn(&bcode_session_models::SessionTokenUsage) -> Option<u32>;

fn session_telemetry(events: &[bcode_session_models::SessionEvent]) -> SessionTelemetry {
    let mut telemetry = SessionTelemetry {
        measurements: EvalMeasurementSet::new(),
        diagnostics: Vec::new(),
        timed_out: false,
        turn_outcome: EvalOutcome::TimedOut,
    };
    let mut tool_counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut tool_errors = 0_u32;
    let mut permissions = 0_u32;
    let mut compactions = 0_u32;
    let mut turn_finished = false;
    let mut cache_rounds: Vec<(Option<String>, bcode_session_models::SessionTokenUsage)> =
        Vec::new();
    let mut session_cache_rounds = BTreeMap::new();
    let mut observed_events = std::collections::BTreeSet::new();
    for event in events {
        if !observed_events.insert((event.session_id, event.sequence)) {
            continue;
        }
        match &event.kind {
            bcode_session_models::SessionEventKind::ToolCallRequested { tool_name, .. }
            | bcode_session_models::SessionEventKind::PositionedToolCallRequested {
                tool_name,
                ..
            } => {
                *tool_counts.entry(tool_name.clone()).or_default() += 1;
            }
            bcode_session_models::SessionEventKind::ToolInvocationResultRecorded { record }
                if record.is_error =>
            {
                tool_errors += 1;
            }
            bcode_session_models::SessionEventKind::ContextCompacted { .. } => {
                compactions += 1;
            }
            bcode_session_models::SessionEventKind::PermissionRequested { .. } => {
                permissions += 1;
            }
            bcode_session_models::SessionEventKind::ModelUsage { usage, .. } => {
                record_cache_round(
                    session_cache_rounds
                        .entry(event.session_id)
                        .or_insert_with(Vec::new),
                    usage,
                );
            }
            bcode_session_models::SessionEventKind::ModelTurnFinished {
                outcome, message, ..
            } => {
                turn_finished = true;
                telemetry.turn_outcome = turn_outcome(outcome);
                if !matches!(outcome, bcode_session_models::ModelTurnOutcome::Completed) {
                    telemetry.diagnostics.push(EvalDiagnostic {
                        severity: EvalDiagnosticSeverity::Error,
                        message: format!(
                            "model turn finished with outcome {outcome:?}: {}",
                            message.clone().unwrap_or_default()
                        ),
                    });
                }
            }
            _ => {}
        }
    }
    for rounds in session_cache_rounds.into_values() {
        cache_rounds.extend(rounds);
    }
    // Usage observations are cumulative per request, not incremental charges.
    // Use the same selected observations as cache ratios for headline totals.
    // A figure no observation reported stays absent: unreported usage is not zero.
    let reported: [(&str, TokenCount); 6] = [
        ("input_tokens", |usage| usage.input_tokens),
        ("output_tokens", |usage| usage.output_tokens),
        (
            "total_tokens",
            bcode_session_models::SessionTokenUsage::metered_total_tokens,
        ),
        ("cached_input_tokens", |usage| usage.cached_input_tokens),
        ("cache_write_input_tokens", |usage| {
            usage.cache_write_input_tokens
        }),
        ("reasoning_tokens", |usage| usage.reasoning_tokens),
    ];
    for (name, count) in reported {
        if let Some(tokens) = cache_rounds
            .iter()
            .filter_map(|(_, usage)| count(usage))
            .reduce(u32::saturating_add)
        {
            telemetry
                .measurements
                .insert(name.into(), f64::from(tokens));
        }
    }
    telemetry.timed_out = !turn_finished;
    telemetry
        .measurements
        .insert("session_event_count".into(), observed_events.len() as f64);
    telemetry.measurements.insert(
        "tool_call_count".into(),
        tool_counts.values().copied().sum::<u32>().into(),
    );
    for (tool, count) in tool_counts {
        telemetry
            .measurements
            .insert(format!("tool_call_count.{tool}"), f64::from(count));
    }
    telemetry
        .measurements
        .insert("context_compaction_count".into(), f64::from(compactions));
    telemetry
        .measurements
        .insert("tool_error_count".into(), f64::from(tool_errors));
    telemetry
        .measurements
        .insert("permission_prompt_count".into(), f64::from(permissions));
    // Per-round cache behavior is judged by the prompt-cache domain so evals, live verification,
    // and CI share one definition of every ratio.
    let observations = cache_rounds
        .iter()
        .enumerate()
        .map(|(round, (_, usage))| {
            bcode_prompt_cache::CacheRoundObservation::from_session_usage(round, usage)
        })
        .collect::<Vec<_>>();
    telemetry
        .measurements
        .extend(bcode_prompt_cache::analysis::measure_rounds(&observations));
    telemetry
}

/// Keep the latest usage observation for each provider request so intermediate cumulative
/// snapshots do not count as separate cache rounds.
fn record_cache_round(
    rounds: &mut Vec<(Option<String>, bcode_session_models::SessionTokenUsage)>,
    usage: &bcode_session_models::SessionTokenUsage,
) {
    if let Some(request_id) = &usage.request_id
        && let Some(existing) = rounds
            .iter_mut()
            .find(|(existing_id, _)| existing_id.as_deref() == Some(request_id.as_str()))
    {
        if !existing.1.terminal && usage.observation_ordinal > existing.1.observation_ordinal {
            existing.1 = usage.clone();
        }
        return;
    }
    rounds.push((usage.request_id.clone(), usage.clone()));
}

/// What the end of a model turn says about the evaluated subject.
const fn turn_outcome(outcome: &bcode_session_models::ModelTurnOutcome) -> EvalOutcome {
    use bcode_session_models::ModelTurnOutcome;
    match outcome {
        ModelTurnOutcome::Completed => EvalOutcome::Passed,
        ModelTurnOutcome::IdleTimeout => EvalOutcome::TimedOut,
        ModelTurnOutcome::ProviderUnavailable => EvalOutcome::NotMeasured,
        ModelTurnOutcome::Cancelled
        | ModelTurnOutcome::Error
        | ModelTurnOutcome::ToolRoundLimitReached => EvalOutcome::Failed,
    }
}

const fn verdict(passed: bool) -> EvalOutcome {
    if passed {
        EvalOutcome::Passed
    } else {
        EvalOutcome::Failed
    }
}

/// Read a file the suite provides, naming it when it cannot be read.
fn read_suite_file(suite_dir: &Path, path: &Path) -> Result<Vec<u8>, EvalError> {
    fs::read(suite_dir.join(path)).map_err(|error| {
        EvalError::Validation(format!(
            "suite file {} could not be read: {error}",
            path.display()
        ))
    })
}

/// Whether a delivered file equals the expected one, and what to say when it does not.
///
/// The subject has to deliver the file, so a missing one fails instead of breaking the judge.
fn snapshot_matches(
    file: &Path,
    path: &Path,
    expected: &[u8],
) -> Result<(bool, String), EvalError> {
    let shown = display_from_current_dir(path);
    if !file.is_file() {
        return Ok((false, format!("snapshot file {shown} is missing")));
    }
    let actual = fs::read(file)?;
    let passed = match (std::str::from_utf8(&actual), std::str::from_utf8(expected)) {
        (Ok(actual), Ok(expected)) => normalize_newlines(actual) == normalize_newlines(expected),
        _ => actual == expected,
    };
    Ok((passed, format!("snapshot mismatch for {shown}")))
}

/// Judge one repetition.
///
/// # Errors
///
/// Returns an error when the judge itself breaks, which says nothing about the subject.
fn run_judge(
    judge: &EvalJudgeConfig,
    suite_dir: &Path,
    rep_dir: &Path,
    workspace: &Path,
    diff: &str,
    measurements: &EvalMeasurementSet,
    variant_id: &str,
) -> Result<EvalJudgeResult, EvalError> {
    let start = Instant::now();
    let mut judge_measurements = EvalMeasurementSet::new();
    let result = match judge {
        EvalJudgeConfig::ExactDiff {
            expected_patch,
            required,
        } => {
            let expected = read_suite_file(suite_dir, expected_patch)?;
            let passed = normalize_patch_for_compare(&String::from_utf8_lossy(&expected))
                == normalize_patch_for_compare(diff);
            EvalJudgeResult {
                kind: "exact_diff".into(),
                passed,
                outcome: Some(verdict(passed)),
                required: *required,
                score: Some(if passed { 1.0 } else { 0.0 }),
                measurements: EvalMeasurementSet::new(),
                diagnostics: diagnostic_if_failed(passed, "git diff did not match expected patch"),
                artifacts: Vec::new(),
            }
        }
        EvalJudgeConfig::Command {
            command,
            timeout_ms,
            expected_exit_code,
            required,
        } => {
            let command = command.replace("{{suite_dir}}", &suite_dir.display().to_string());
            let mut child = shell_command(&command, rep_dir);
            child
                .current_dir(workspace)
                .env("BCODE_EVAL_WORKSPACE", workspace);
            // Independent judges are post-execution diagnostic evidence, not ordinary task
            // execution. They may consume the reserved evidence/reconciliation allowance,
            // but the process boundary still clamps them to the caller's total deadline.
            let (exit_code, timed_out, stdout, stderr) = process::bounded_command(
                child,
                std::time::Duration::from_millis(*timeout_ms),
                rep_dir,
                &format!("judge-command-{}", start.elapsed().as_nanos()),
            )?;
            if timed_out && start.elapsed() < Duration::from_millis(*timeout_ms) {
                return Err(EvalError::Validation(
                    "the run's execution budget ended before the judge command's own limit".into(),
                ));
            }
            let code = exit_code.unwrap_or(-1);
            let stdout_path = rep_dir.join(format!(
                "judge-command-{}.stdout.log",
                start.elapsed().as_nanos()
            ));
            let stderr_path = rep_dir.join(format!(
                "judge-command-{}.stderr.log",
                start.elapsed().as_nanos()
            ));
            fs::write(&stdout_path, &stdout)?;
            fs::write(&stderr_path, &stderr)?;
            judge_measurements.insert("judge_command_exit_code".into(), f64::from(code));
            let passed = !timed_out && code == *expected_exit_code;
            EvalJudgeResult {
                kind: "command".into(),
                passed,
                outcome: Some(if timed_out {
                    EvalOutcome::TimedOut
                } else {
                    verdict(passed)
                }),
                required: *required,
                score: Some(if passed { 1.0 } else { 0.0 }),
                measurements: judge_measurements,
                diagnostics: diagnostic_if_failed(
                    passed,
                    &if timed_out {
                        format!("command judge ran into its limit of {timeout_ms}ms")
                    } else {
                        format!("command judge exited {code}, expected {expected_exit_code}")
                    },
                ),
                artifacts: vec![
                    EvalArtifactRef {
                        kind: "judge_stdout".into(),
                        path: stdout_path,
                    },
                    EvalArtifactRef {
                        kind: "judge_stderr".into(),
                        path: stderr_path,
                    },
                ],
            }
        }
        EvalJudgeConfig::FileSnapshot {
            path,
            expected,
            required,
        } => {
            let expected = read_suite_file(suite_dir, expected)?;
            let (passed, mismatch) = snapshot_matches(&workspace.join(path), path, &expected)?;
            EvalJudgeResult {
                kind: "file_snapshot".into(),
                passed,
                outcome: Some(verdict(passed)),
                required: *required,
                score: Some(if passed { 1.0 } else { 0.0 }),
                measurements: EvalMeasurementSet::new(),
                diagnostics: diagnostic_if_failed(passed, &mismatch),
                artifacts: Vec::new(),
            }
        }
        EvalJudgeConfig::Regex {
            target,
            pattern,
            should_match,
            required,
        } => {
            let haystack = regex_target(*target, rep_dir, diff)?;
            let matched = Regex::new(pattern)?.is_match(&haystack);
            let passed = matched == *should_match;
            EvalJudgeResult {
                kind: "regex".into(),
                passed,
                outcome: Some(verdict(passed)),
                required: *required,
                score: Some(if passed { 1.0 } else { 0.0 }),
                measurements: EvalMeasurementSet::new(),
                diagnostics: diagnostic_if_failed(passed, "regex judge expectation was not met"),
                artifacts: Vec::new(),
            }
        }
        EvalJudgeConfig::MetricThreshold {
            metric,
            min,
            max,
            required,
            variants,
        } => {
            if !variants.is_empty() && !variants.iter().any(|id| id == variant_id) {
                EvalJudgeResult {
                    kind: "metric_threshold".into(),
                    passed: true,
                    outcome: Some(EvalOutcome::NotMeasured),
                    required: false,
                    score: None,
                    measurements: EvalMeasurementSet::new(),
                    diagnostics: vec![EvalDiagnostic {
                        severity: EvalDiagnosticSeverity::Info,
                        message: format!(
                            "metric {metric} threshold does not apply to variant {variant_id}"
                        ),
                    }],
                    artifacts: Vec::new(),
                }
            } else {
                let value = measurements.get(metric).copied();
                let passed = value.is_some_and(|value| {
                    min.is_none_or(|min| value >= min) && max.is_none_or(|max| value <= max)
                });
                EvalJudgeResult {
                    kind: "metric_threshold".into(),
                    passed,
                    outcome: Some(if value.is_some() {
                        verdict(passed)
                    } else {
                        EvalOutcome::NotMeasured
                    }),
                    required: *required,
                    score: value.map(|_| if passed { 1.0 } else { 0.0 }),
                    measurements: EvalMeasurementSet::new(),
                    diagnostics: diagnostic_if_failed(
                        passed,
                        &if value.is_some() {
                            format!(
                                "metric {metric} was outside threshold (value={value:?}, min={min:?}, max={max:?})"
                            )
                        } else {
                            format!("metric {metric} was not measured")
                        },
                    ),
                    artifacts: Vec::new(),
                }
            }
        }
    };
    let mut result = result;
    result.measurements.insert(
        format!("judge_{}_wall_time_ms", result.kind),
        start.elapsed().as_millis() as f64,
    );
    Ok(result)
}

/// Options for starting an eval improvement campaign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalImprovementStartOptions {
    /// Output root for campaign directories.
    pub output_root: PathBuf,
    /// Optional explicit campaign id.
    pub campaign_id: Option<String>,
    /// Optional campaign name.
    pub name: Option<String>,
    /// Optional baseline run directory or summary path.
    pub baseline_run: Option<PathBuf>,
    /// Campaign objective/display lens.
    pub objective: EvalImprovementObjective,
}

/// Options for manually recording an improvement generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalImprovementRecordOptions {
    /// Campaign directory or campaign.json path.
    pub campaign: PathBuf,
    /// Parent generation id, the latest generation when `None`.
    pub parent_id: Option<String>,
    /// Branch name.
    pub branch: String,
    /// Delta kind.
    pub delta_kind: EvalImprovementDeltaKind,
    /// Delta summary.
    pub summary: String,
    /// Optional run directory or summary path.
    pub run: Option<PathBuf>,
    /// Optional patch path to copy into the generation delta directory.
    pub patch: Option<PathBuf>,
    /// Overlay paths to copy into the generation delta directory.
    pub overlays: Vec<PathBuf>,
    /// Affected files, relative to repository root when possible.
    pub affected_files: Vec<PathBuf>,
    /// Runtime surfaces affected by this delta.
    pub affected_surfaces: Vec<String>,
    /// Expected impact before running the generation.
    pub expected_impact: Option<String>,
    /// Risk level.
    pub risk: EvalImprovementRisk,
    /// Optional rationale.
    pub rationale: Option<String>,
}

/// Start an eval improvement campaign with a baseline generation.
///
/// # Errors
///
/// Returns an error when the suite or the baseline run cannot be loaded, the campaign id is
/// invalid, artifacts cannot be written, or the campaign already exists.
pub fn start_improvement_campaign(
    suite_path: impl AsRef<Path>,
    options: EvalImprovementStartOptions,
) -> Result<EvalImprovementCampaign, EvalError> {
    let suite_path = suite_path.as_ref();
    let suite = load_suite(suite_path)?;
    let now = unix_ms();
    let campaign_id = options
        .campaign_id
        .unwrap_or_else(|| format!("{}-{now}", suite.id));
    validate_id("campaign", &campaign_id)?;
    let output_dir = options.output_root.join(&campaign_id);
    if output_dir.exists() {
        return Err(EvalError::Validation(format!(
            "campaign already exists: {}",
            display_from_current_dir(&output_dir)
        )));
    }
    let baseline_run = options
        .baseline_run
        .map(|path| load_generation_run(&path))
        .transpose()?
        .map(|(run_dir, _)| run_dir);
    fs::create_dir_all(output_dir.join("generations/0000-baseline/delta"))?;
    fs::create_dir_all(output_dir.join("branches"))?;
    fs::create_dir_all(output_dir.join("reports"))?;
    fs::copy(suite_path, output_dir.join("suite.snapshot.toml"))?;

    let campaign = EvalImprovementCampaign {
        schema_version: CURRENT_IMPROVEMENT_SCHEMA_VERSION,
        id: campaign_id,
        name: options
            .name
            .unwrap_or_else(|| format!("{} improvement", suite.name)),
        suite_path: std::path::absolute(suite_path)?,
        suite_id: suite.id,
        created_unix_ms: now,
        output_dir: output_dir.clone(),
        baseline_generation_id: "0000-baseline".to_string(),
        latest_generation_id: Some("0000-baseline".to_string()),
        best_generation_id: Some("0000-baseline".to_string()),
        objective: options.objective,
        metadata: BTreeMap::new(),
    };
    let generation = EvalImprovementGeneration {
        id: "0000-baseline".to_string(),
        parent_id: None,
        branch: "main".to_string(),
        created_unix_ms: now,
        delta: EvalImprovementDelta {
            kind: EvalImprovementDeltaKind::Baseline,
            summary: "Baseline generation".to_string(),
            affected_files: Vec::new(),
            affected_surfaces: Vec::new(),
            patch_path: None,
            overlay_paths: Vec::new(),
            rationale: Some("Initial campaign baseline".to_string()),
            expected_impact: None,
            risk: EvalImprovementRisk::Low,
        },
        run_dir: baseline_run,
        vs_parent: None,
        vs_baseline: None,
        verdict: EvalImprovementVerdict {
            status: EvalImprovementVerdictStatus::Baseline,
            rationale: Some("Baseline generation".to_string()),
            promotable: false,
            decided_by: None,
            decided_unix_ms: None,
        },
        metadata: BTreeMap::new(),
    };
    write_json_pretty(output_dir.join("campaign.json"), &campaign)?;
    write_generation(&output_dir, &generation)?;
    write_campaign_report(&campaign)?;
    Ok(campaign)
}

/// Record a manual improvement generation in a campaign.
///
/// # Errors
///
/// Returns an error when the campaign or a run cannot be loaded, the parent is missing, or
/// artifacts cannot be written.
pub fn record_improvement_generation(
    options: EvalImprovementRecordOptions,
) -> Result<EvalImprovementGeneration, EvalError> {
    let mut campaign = load_improvement_campaign(&options.campaign)?;
    let campaign_dir = campaign.output_dir.clone();
    let parent_id = options
        .parent_id
        .clone()
        .or_else(|| campaign.latest_generation_id.clone())
        .unwrap_or_else(|| campaign.baseline_generation_id.clone());
    let parent = load_improvement_generation(&campaign_dir, &parent_id)?;
    let baseline = load_improvement_generation(&campaign_dir, &campaign.baseline_generation_id)?;
    let load = |path: &PathBuf| load_generation_run(path);
    let run = options.run.as_ref().map(load).transpose()?;
    let parent_run = parent.run_dir.as_ref().map(load).transpose()?;
    let baseline_run = baseline.run_dir.as_ref().map(load).transpose()?;
    let next_id = next_generation_id(&campaign_dir)?;
    let generation_dir = campaign_dir.join("generations").join(&next_id);
    fs::create_dir_all(generation_dir.join("delta"))?;
    let patch_path = if let Some(patch) = options.patch.as_ref() {
        let destination = generation_dir.join("delta/patch.diff");
        fs::copy(patch, &destination)?;
        Some(PathBuf::from("delta/patch.diff"))
    } else {
        None
    };
    let mut overlay_paths = Vec::new();
    for (index, overlay) in options.overlays.iter().enumerate() {
        if !overlay.is_file() {
            return Err(EvalError::Validation(format!(
                "overlay is not a file: {}",
                display_from_current_dir(overlay)
            )));
        }
        let extension = overlay
            .extension()
            .map_or_else(String::new, |value| format!(".{}", value.to_string_lossy()));
        let relative = PathBuf::from(format!("delta/overlay-{:02}{extension}", index + 1));
        fs::copy(overlay, generation_dir.join(&relative))?;
        overlay_paths.push(relative);
    }
    let (run_dir, run) = run.unzip();
    let delta_from = |before: Option<&(PathBuf, EvalRunResult)>| {
        let (_, before) = before?;
        Some(metric_delta_set(before, run.as_ref()?))
    };
    let vs_parent = delta_from(parent_run.as_ref());
    let vs_baseline = delta_from(baseline_run.as_ref());
    let verdict = generation_verdict(
        &parent_id,
        parent_run.as_ref().map(|(_, run)| run),
        run.as_ref(),
    );
    let generation = EvalImprovementGeneration {
        id: next_id.clone(),
        parent_id: Some(parent_id),
        branch: options.branch,
        created_unix_ms: unix_ms(),
        delta: EvalImprovementDelta {
            kind: options.delta_kind,
            summary: options.summary,
            affected_files: options.affected_files,
            affected_surfaces: options.affected_surfaces,
            patch_path,
            overlay_paths,
            rationale: options.rationale,
            expected_impact: options.expected_impact,
            risk: options.risk,
        },
        run_dir,
        vs_parent,
        vs_baseline,
        verdict,
        metadata: BTreeMap::new(),
    };
    write_generation(&campaign_dir, &generation)?;
    campaign.latest_generation_id = Some(next_id.clone());
    if generation.verdict.status == EvalImprovementVerdictStatus::Improved {
        campaign.best_generation_id = Some(next_id);
    }
    write_json_pretty(campaign_dir.join("campaign.json"), &campaign)?;
    write_campaign_report(&campaign)?;
    Ok(generation)
}

/// Options for updating a generation's human-review decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalImprovementDecisionOptions {
    /// Campaign directory or campaign JSON path.
    pub campaign: PathBuf,
    /// Generation id to update.
    pub generation_id: String,
    /// New terminal decision.
    pub status: EvalImprovementVerdictStatus,
    /// Required human-readable rationale.
    pub rationale: String,
    /// Optional actor responsible for the decision.
    pub actor: Option<String>,
}

/// Promote or reject an improvement generation.
///
/// # Errors
///
/// Returns an error when:
///
/// * The campaign or generation cannot be loaded.
/// * The requested status is not `Promoted` or `Rejected`.
/// * The rationale is empty.
/// * A baseline generation is selected.
/// * A generation is to be promoted without a run, without a pass, or without a parent run that
///   it was compared with.
/// * The updated artifacts cannot be written.
pub fn decide_improvement_generation(
    options: &EvalImprovementDecisionOptions,
) -> Result<EvalImprovementGeneration, EvalError> {
    if !matches!(
        options.status,
        EvalImprovementVerdictStatus::Promoted | EvalImprovementVerdictStatus::Rejected
    ) {
        return Err(EvalError::Validation(
            "generation decision must be promoted or rejected".to_string(),
        ));
    }
    let rationale = options.rationale.trim();
    if rationale.is_empty() {
        return Err(EvalError::Validation(
            "generation decision rationale is required".to_string(),
        ));
    }
    let mut campaign = load_improvement_campaign(&options.campaign)?;
    let campaign_dir = campaign.output_dir.clone();
    let mut generation = load_improvement_generation(&campaign_dir, &options.generation_id)?;
    if generation.id == campaign.baseline_generation_id {
        return Err(EvalError::Validation(
            "the baseline generation cannot be promoted or rejected".to_string(),
        ));
    }
    if options.status == EvalImprovementVerdictStatus::Promoted {
        check_promotion_evidence(&campaign_dir, &generation)?;
    }
    generation.verdict.status = options.status;
    generation.verdict.rationale = Some(rationale.to_string());
    generation.verdict.promotable = false;
    generation.verdict.decided_by = options
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|actor| !actor.is_empty())
        .map(str::to_string);
    generation.verdict.decided_unix_ms = Some(unix_ms());
    if options.status == EvalImprovementVerdictStatus::Promoted {
        campaign.best_generation_id = Some(generation.id.clone());
    }
    write_generation(&campaign_dir, &generation)?;
    write_json_pretty(campaign_dir.join("campaign.json"), &campaign)?;
    write_campaign_report(&campaign)?;
    Ok(generation)
}

/// A reviewer may weigh the evidence for a promotion, but there has to be some.
fn check_promotion_evidence(
    campaign_dir: &Path,
    generation: &EvalImprovementGeneration,
) -> Result<(), EvalError> {
    let refuse = |reason: String| {
        Err(EvalError::Validation(format!(
            "generation {} cannot be promoted: {reason}",
            generation.id
        )))
    };
    let Some(run_dir) = &generation.run_dir else {
        return refuse("it has no run".to_owned());
    };
    let outcomes = load_run_result(run_dir)?.outcome_counts();
    if outcomes.passed == 0 {
        return refuse(format!("nothing in its run passed ({outcomes})"));
    }
    let Some(parent_id) = &generation.parent_id else {
        return refuse("it has no parent to compare with".to_owned());
    };
    if load_improvement_generation(campaign_dir, parent_id)?
        .run_dir
        .is_none()
    {
        return refuse(format!(
            "there is no baseline, because its parent {parent_id} has no run"
        ));
    }
    Ok(())
}

/// Load an eval improvement campaign.
///
/// `output_dir` is the directory the campaign was loaded from, wherever it was started or moved.
///
/// # Errors
///
/// Returns an error when the campaign JSON cannot be read or decoded.
pub fn load_improvement_campaign(
    path: impl AsRef<Path>,
) -> Result<EvalImprovementCampaign, EvalError> {
    let path = path.as_ref();
    let campaign_path = if path.is_dir() {
        path.join("campaign.json")
    } else {
        path.to_path_buf()
    };
    let mut campaign =
        serde_json::from_str::<EvalImprovementCampaign>(&fs::read_to_string(&campaign_path)?)?;
    campaign.output_dir = parent_dir(&campaign_path).to_path_buf();
    Ok(campaign)
}

/// Load all generations for a campaign.
///
/// # Errors
///
/// Returns an error when the campaign or a generation cannot be read.
pub fn load_improvement_generations(
    campaign: impl AsRef<Path>,
) -> Result<Vec<EvalImprovementGeneration>, EvalError> {
    let campaign = load_improvement_campaign(campaign)?;
    let generations_dir = campaign.output_dir.join("generations");
    let mut generations = Vec::new();
    for entry in fs::read_dir(generations_dir)? {
        let entry = entry?;
        if !entry.path().is_dir() {
            continue;
        }
        let generation_path = entry.path().join("generation.json");
        if generation_path.exists() {
            generations.push(serde_json::from_str::<EvalImprovementGeneration>(
                &fs::read_to_string(generation_path)?,
            )?);
        }
    }
    generations.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(generations)
}

/// Render a Markdown improvement campaign report.
#[must_use]
pub fn render_improvement_campaign_markdown(
    campaign: &EvalImprovementCampaign,
    generations: &[EvalImprovementGeneration],
) -> String {
    let mut output = String::new();
    output.push_str(&format!(
        "# Eval Improvement Campaign: {}\n\n",
        campaign.name
    ));
    output.push_str(&format!("* Campaign: `{}`\n", campaign.id));
    output.push_str(&format!("* Suite: `{}`\n", campaign.suite_id));
    output.push_str(&format!(
        "* Baseline generation: `{}`\n",
        campaign.baseline_generation_id
    ));
    if let Some(best) = &campaign.best_generation_id {
        output.push_str(&format!("* Best generation: `{best}`\n"));
    }
    output.push_str("\n| Generation | Parent | Branch | Delta | Results | Pass rate | Score | Verdict | Reason |\n");
    output.push_str("|---|---|---|---|---|---:|---:|---|---|\n");
    for generation in generations {
        let (outcomes, pass_rate, score) = generation
            .run_dir
            .as_deref()
            .and_then(|path| load_run_result(path).ok())
            .map_or((None, None, None), |run| {
                (
                    Some(run.outcome_counts()),
                    Some(run_pass_rate(&run)),
                    Some(best_overall_score(&run)),
                )
            });
        output.push_str(&format!(
            "| `{}` | {} | `{}` | {} | {} | {} | {} | {:?} | {} |\n",
            generation.id,
            generation
                .parent_id
                .as_ref()
                .map_or_else(|| "—".to_string(), |id| format!("`{id}`")),
            generation.branch,
            generation.delta.summary.replace('|', "\\|"),
            outcomes.map_or_else(|| "—".to_string(), |outcomes| outcomes.to_string()),
            pass_rate.map_or_else(|| "—".to_string(), |value| format!("{:.1}%", value * 100.0)),
            score.map_or_else(|| "—".to_string(), |value| format!("{value:.3}")),
            generation.verdict.status,
            generation.verdict.rationale.as_deref().map_or_else(
                || "—".to_string(),
                |text| one_line(text).replace('|', "\\|")
            ),
        ));
    }
    output
}

fn write_campaign_report(campaign: &EvalImprovementCampaign) -> Result<(), EvalError> {
    let generations = load_improvement_generations(&campaign.output_dir).unwrap_or_default();
    fs::write(
        campaign.output_dir.join("reports/campaign.md"),
        render_improvement_campaign_markdown(campaign, &generations),
    )?;
    Ok(())
}

fn write_generation(
    campaign_dir: &Path,
    generation: &EvalImprovementGeneration,
) -> Result<(), EvalError> {
    let generation_dir = campaign_dir.join("generations").join(&generation.id);
    fs::create_dir_all(&generation_dir)?;
    write_json_pretty(generation_dir.join("generation.json"), generation)?;
    fs::write(
        generation_dir.join("delta/summary.md"),
        delta_markdown(generation),
    )?;
    Ok(())
}

fn delta_markdown(generation: &EvalImprovementGeneration) -> String {
    format!(
        "# Generation {} Delta\n\n* Kind: `{:?}`\n* Summary: {}\n* Risk: `{:?}`\n\n{}\n",
        generation.id,
        generation.delta.kind,
        generation.delta.summary,
        generation.delta.risk,
        generation.delta.rationale.clone().unwrap_or_default()
    )
}

fn load_improvement_generation(
    campaign_dir: &Path,
    id: &str,
) -> Result<EvalImprovementGeneration, EvalError> {
    Ok(serde_json::from_str::<EvalImprovementGeneration>(
        &fs::read_to_string(
            campaign_dir
                .join("generations")
                .join(id)
                .join("generation.json"),
        )?,
    )?)
}

fn next_generation_id(campaign_dir: &Path) -> Result<String, EvalError> {
    let generations = load_improvement_generations(campaign_dir)?;
    let mut max_id = 0_u32;
    for generation in generations {
        if let Ok(value) = generation.id.parse::<u32>() {
            max_id = max_id.max(value);
        }
    }
    Ok(format!("{:04}", max_id + 1))
}

/// Load the run at a run directory or summary path, with the absolute directory to keep for it.
///
/// A campaign outlives the working directory it was recorded from, so it keeps no relative path.
fn load_generation_run(path: &Path) -> Result<(PathBuf, EvalRunResult), EvalError> {
    let run = load_run_result(path).map_err(|error| {
        EvalError::Validation(format!(
            "eval run {} could not be loaded: {error}",
            path.display()
        ))
    })?;
    let directory = if path.is_dir() {
        path
    } else {
        parent_dir(path)
    };
    Ok((directory.canonicalize()?, run))
}

/// The change of each metric either run has. A value a run lacks stays unknown, not zero.
fn metric_delta_set(
    before: &EvalRunResult,
    after: &EvalRunResult,
) -> EvalImprovementMetricDeltaSet {
    let before = run_summary_metrics(before);
    let after = run_summary_metrics(after);
    before
        .keys()
        .chain(after.keys())
        .map(|key| {
            let before = before.get(key).copied();
            let after = after.get(key).copied();
            let absolute = before.zip(after).map(|(before, after)| after - before);
            let percent = before
                .zip(absolute)
                .filter(|(before, _)| before.abs() >= f64::EPSILON)
                .map(|(before, absolute)| absolute / before * 100.0);
            (
                key.clone(),
                EvalImprovementMetricDelta {
                    before,
                    after,
                    absolute,
                    percent,
                },
            )
        })
        .collect()
}

fn run_summary_metrics(run: &EvalRunResult) -> BTreeMap<String, f64> {
    let mut metrics = BTreeMap::new();
    metrics.insert("pass_rate".to_string(), run_pass_rate(run));
    metrics.insert("overall_score".to_string(), best_overall_score(run));
    for variant in &run.variants {
        for (key, value) in &variant.measurements {
            metrics
                .entry(key.clone())
                .and_modify(|existing| *existing = existing.midpoint(*value))
                .or_insert(*value);
        }
    }
    metrics
}

fn run_pass_rate(run: &EvalRunResult) -> f64 {
    if run.variants.is_empty() {
        return 0.0;
    }
    run.variants
        .iter()
        .map(|variant| variant.pass_rate)
        .sum::<f64>()
        / run.variants.len() as f64
}

fn best_overall_score(run: &EvalRunResult) -> f64 {
    run.variants
        .iter()
        .map(|variant| variant.score.overall)
        .fold(0.0_f64, f64::max)
}

/// Whether the run missed something other than its repetitions: a required comparison, or a gate
/// that only the run's own outcome tells.
fn missed_beyond_repetitions(run: &EvalRunResult) -> bool {
    missed_comparison(run).is_some()
        || (run.outcome_counts().outcome() == EvalOutcome::Passed
            && run.effective_outcome() != EvalOutcome::Passed)
}

fn missed_comparison(run: &EvalRunResult) -> Option<&bcode_eval_models::EvalComparisonResult> {
    run.comparisons.iter().find(|comparison| {
        comparison.required && comparison.effective_outcome() != EvalOutcome::Passed
    })
}

fn missed_requirement(run: &EvalRunResult) -> String {
    missed_comparison(run).map_or_else(
        || format!("itself is {}", run.effective_outcome()),
        |comparison| format!("missed a required comparison: {}", comparison.detail),
    )
}

fn generation_verdict(
    parent_id: &str,
    parent: Option<&EvalRunResult>,
    run: Option<&EvalRunResult>,
) -> EvalImprovementVerdict {
    let (status, rationale) = match (parent, run) {
        (_, None) => (
            EvalImprovementVerdictStatus::NeedsReview,
            "This generation has no run".to_owned(),
        ),
        (None, Some(_)) => (
            EvalImprovementVerdictStatus::NoBaseline,
            format!("No baseline: parent {parent_id} has no run to compare with"),
        ),
        (Some(parent), Some(run)) => {
            let before = parent.outcome_counts();
            let after = run.outcome_counts();
            if before.without_verdict() > 0 || after.without_verdict() > 0 {
                (
                    EvalImprovementVerdictStatus::NeedsReview,
                    format!(
                        "Repetitions without a verdict: parent {before}; this generation {after}"
                    ),
                )
            } else {
                let (before, after) = (run_pass_rate(parent), run_pass_rate(run));
                let rates = format!(
                    "Pass rate {:.1}% against {:.1}% of parent {parent_id}",
                    after * 100.0,
                    before * 100.0
                );
                match after.total_cmp(&before) {
                    std::cmp::Ordering::Less => (EvalImprovementVerdictStatus::Regressed, rates),
                    // The repetitions are not all a run requires, such as a comparison.
                    _ if missed_beyond_repetitions(run) => (
                        EvalImprovementVerdictStatus::NeedsReview,
                        format!("{rates}, but the run {}", missed_requirement(run)),
                    ),
                    std::cmp::Ordering::Greater => (EvalImprovementVerdictStatus::Improved, rates),
                    std::cmp::Ordering::Equal => (EvalImprovementVerdictStatus::Mixed, rates),
                }
            }
        }
    };
    EvalImprovementVerdict {
        status,
        rationale: Some(rationale),
        promotable: status == EvalImprovementVerdictStatus::Improved,
        decided_by: None,
        decided_unix_ms: None,
    }
}

fn write_json_pretty(path: impl AsRef<Path>, value: &impl Serialize) -> Result<(), EvalError> {
    if let Some(parent) = path.as_ref().parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(value)?)?;
    Ok(())
}

/// Create a useful eval suite skeleton on disk.
///
/// # Errors
///
/// Returns an error when the id is invalid, `suite.toml` already exists, or writing fails. Other
/// existing files, such as the example fixture's `README.md`, are overwritten.
pub fn init_suite(directory: impl AsRef<Path>, id: &str, name: &str) -> Result<(), EvalError> {
    validate_id("suite", id)?;
    let directory = directory.as_ref();
    fs::create_dir_all(directory.join("cases/example/input"))?;
    let suite_path = directory.join("suite.toml");
    if suite_path.exists() {
        return Err(EvalError::Validation(format!(
            "suite already exists: {}",
            display_from_current_dir(&suite_path)
        )));
    }
    let name = toml_string(name);
    let suite = format!(
        r#"schema_version = 1
id = "{id}"
name = {name}
description = "TODO: describe what this suite evaluates."

[run]
repetitions = 3
timeout_ms = 120000
isolation = "temp_copy"
randomize_case_order = false
fail_fast = false

[score]
correctness = 0.70
efficiency = 0.15
speed = 0.10
cost = 0.0
stability = 0.05
correctness_required = true

[[score.metrics]]
metric = "total_tokens"
direction = "lower_is_better"
weight = 2
target = 50000

[[score.metrics]]
metric = "wall_time_ms"
direction = "lower_is_better"
weight = 1
target = 60000

[regression]
min_pass_rate = 0.95
max_token_increase_percent = 15.0
max_latency_increase_percent = 25.0
fail_on_new_failure = true

[[variants]]
id = "baseline"
name = "Baseline command"
executor = "command"
command = "echo TODO: implement variant command using $BCODE_EVAL_PROMPT"

[[cases]]
id = "example"
name = "Example case"
fixture = "cases/example/input"
prompt = "TODO: describe the task."
timeout_ms = 60000

[[cases.judges]]
type = "regex"
target = "stdout"
pattern = "TODO"
should_match = true
required = true
"#
    );
    fs::write(suite_path, suite)?;
    fs::write(
        directory.join("cases/example/input/README.md"),
        "# Example eval fixture\n\nReplace this with a real fixture.\n",
    )?;
    Ok(())
}

/// Bless an expected patch by copying and normalizing a run diff.
///
/// # Errors
///
/// Returns an error when reading or writing fails.
pub fn bless_expected_patch(
    diff_path: impl AsRef<Path>,
    expected_patch_path: impl AsRef<Path>,
) -> Result<(), EvalError> {
    let diff = fs::read_to_string(diff_path)?;
    if let Some(parent) = expected_patch_path.as_ref().parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(expected_patch_path, normalize_patch_for_bless(&diff))?;
    Ok(())
}

fn normalize_patch_for_bless(value: &str) -> String {
    let mut normalized = normalize_newlines(value)
        .lines()
        .filter(|line| !line.starts_with("index "))
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    normalized.push('\n');
    normalized
}

/// List model-callable tools exposed by loaded tool-provider plugins.
///
/// Starts the daemon if needed.
///
/// # Errors
///
/// Returns an error when the daemon or a tool provider rejects the request.
///
/// # Panics
///
/// Panics when called from within a Tokio runtime.
pub fn list_loaded_tools() -> Result<Vec<bcode_tool::ToolDefinition>, EvalError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let client = bcode_client::BcodeClient::default_endpoint();
        client
            .ensure_daemon_available()
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        let services = client
            .plugin_services()
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        let mut tools = Vec::new();
        for service in services
            .into_iter()
            .filter(|service| service.interface_id == bcode_tool::contract::INTERFACE_ID_STR)
        {
            let frame = tool_frame(bcode_plugin_sdk::tool_service::list_tools_request())?;
            let response = client
                .invoke_plugin_service(
                    service.plugin_id,
                    frame.interface_id,
                    frame.operation,
                    frame.payload,
                )
                .await
                .map_err(|error| EvalError::Client(error.to_string()))?;
            let list = decode_plugin_service_payload::<
                bcode_tool::contract::client::ListToolsEndpoint,
            >("tool provider", response)?;
            tools.extend(list.tools);
        }
        tools.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(tools)
    })
}

/// Export a session history as replay JSONL.
///
/// Starts the daemon if needed.
///
/// # Errors
///
/// Returns an error when the session id is invalid, the daemon/session cannot be read, or writing
/// fails.
///
/// # Panics
///
/// Panics when called from within a Tokio runtime.
pub fn export_session_replay(
    session_id: &str,
    output_path: impl AsRef<Path>,
) -> Result<(), EvalError> {
    let session_id = session_id
        .parse::<bcode_session_models::SessionId>()
        .map_err(|error| EvalError::Validation(format!("invalid session id: {error}")))?;
    let output_path = output_path.as_ref();
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let client = bcode_client::BcodeClient::default_endpoint();
        client
            .ensure_daemon_available()
            .await
            .map_err(|error| EvalError::Client(error.to_string()))?;
        let mut file = File::create(output_path)?;
        let mut cursor = None;
        loop {
            let page = client
                .session_history_page(
                    session_id,
                    bcode_session_models::SessionHistoryQuery {
                        cursor,
                        limit: 500,
                        direction: bcode_session_models::SessionHistoryDirection::Forward,
                    },
                )
                .await
                .map_err(|error| EvalError::Client(error.to_string()))?;
            for event in &page.events {
                writeln!(file, "{}", serde_json::to_string(event)?)?;
            }
            if !page.has_more {
                break;
            }
            cursor = page.next_cursor;
        }
        Ok(())
    })
}

/// Discover suite manifests below a root directory.
///
/// A root that does not exist yields an empty list.
///
/// # Errors
///
/// Returns an error when directory traversal fails.
pub fn list_suites(root: impl AsRef<Path>) -> Result<Vec<PathBuf>, EvalError> {
    let mut suites = Vec::new();
    collect_suites(root.as_ref(), &mut suites)?;
    suites.sort();
    Ok(suites)
}

fn collect_suites(path: &Path, suites: &mut Vec<PathBuf>) -> Result<(), EvalError> {
    if !path.exists() {
        return Ok(());
    }
    if path.join("suite.toml").exists() {
        suites.push(path.join("suite.toml"));
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_suites(&entry.path(), suites)?;
        }
    }
    Ok(())
}

/// Add a case fixture skeleton to a suite directory.
///
/// # Errors
///
/// Returns an error when the case id is invalid, the case already exists, `from_dir` or
/// `suite.toml` cannot be read, or writing fails.
pub fn add_case(
    suite_dir: impl AsRef<Path>,
    case_id: &str,
    case_name: &str,
    from_dir: Option<&Path>,
) -> Result<(), EvalError> {
    validate_id("case", case_id)?;
    let suite_dir = suite_dir.as_ref();
    let case_dir = suite_dir.join("cases").join(case_id);
    if case_dir.exists() {
        return Err(EvalError::Validation(format!(
            "case already exists: {}",
            display_from_current_dir(&case_dir)
        )));
    }
    let input = case_dir.join("input");
    if let Some(from_dir) = from_dir {
        copy_dir_all(from_dir, &input)?;
    } else {
        fs::create_dir_all(&input)?;
        fs::write(input.join("README.md"), "# Eval fixture\n")?;
    }
    fs::write(case_dir.join("expected.patch"), "")?;
    let suite_path = suite_dir.join("suite.toml");
    let mut suite = fs::read_to_string(&suite_path)?;
    let case_name = toml_string(case_name);
    suite.push_str(&format!(
        "\n[[cases]]\nid = \"{case_id}\"\nname = {case_name}\nfixture = \"cases/{case_id}/input\"\nprompt = \"TODO: describe the task.\"\ntimeout_ms = 60000\n\n[[cases.judges]]\ntype = \"exact_diff\"\nexpected_patch = \"cases/{case_id}/expected.patch\"\nrequired = true\n"
    ));
    fs::write(suite_path, suite)?;
    Ok(())
}

/// Capture a case expected patch from a run diff.
///
/// # Errors
///
/// Returns an error when reading or writing fails.
pub fn capture_expected_patch(
    diff_path: impl AsRef<Path>,
    suite_dir: impl AsRef<Path>,
    case_id: &str,
) -> Result<(), EvalError> {
    bless_expected_patch(
        diff_path,
        suite_dir
            .as_ref()
            .join("cases")
            .join(case_id)
            .join("expected.patch"),
    )
}

/// An artifact's path below its run directory; absolute paths stay as they are.
///
/// Executors record artifacts relative to the repetition, the runner relative to the run.
#[must_use]
pub fn artifact_path(repetition: &EvalRepetitionResult, artifact: &EvalArtifactRef) -> PathBuf {
    let directory = PathBuf::from("cases")
        .join(&repetition.case_id)
        .join("variants")
        .join(&repetition.variant_id)
        .join("repetitions")
        .join(format!("{:04}", repetition.repetition));
    if artifact.path.is_absolute() || artifact.path.starts_with(&directory) {
        artifact.path.clone()
    } else {
        directory.join(&artifact.path)
    }
}

/// Load an eval run result from `summary.json` or a run directory.
///
/// A result written before outcomes were recorded gets the outcomes its measurements imply. Those
/// can take back a pass, such as that of a command that ran into its time limit.
///
/// # Errors
///
/// Returns an error when the summary cannot be read or parsed.
pub fn load_run_result(path: impl AsRef<Path>) -> Result<EvalRunResult, EvalError> {
    let path = path.as_ref();
    let summary = if path.is_dir() {
        path.join("summary.json")
    } else {
        path.to_path_buf()
    };
    parse_run_result(&fs::read_to_string(summary)?)
}

fn parse_run_result(text: &str) -> Result<EvalRunResult, EvalError> {
    let mut run = serde_json::from_str(text)?;
    fill_outcomes(&mut run);
    Ok(run)
}

/// Where the latency of an older result is kept. It includes judging, unlike `wall_time_ms` since
/// outcomes are recorded, so the two must not be compared under one name.
const JUDGED_WALL_TIME: &str = "wall_time_with_judging_ms";

fn set_judged_latency_apart(measurements: &mut EvalMeasurementSet) {
    if let Some(value) = measurements.remove("wall_time_ms") {
        measurements.insert(JUDGED_WALL_TIME.into(), value);
    }
}

/// Record the outcomes an older result implies, and correct what followed from a false pass.
fn fill_outcomes(run: &mut EvalRunResult) {
    if run.outcome.is_some() {
        return;
    }
    for variant in &mut run.variants {
        set_judged_latency_apart(&mut variant.measurements);
        for case in &mut variant.cases {
            for repetition in &mut case.repetitions {
                set_judged_latency_apart(&mut repetition.measurements);
                let outcome = repetition.effective_outcome();
                repetition.outcome = Some(outcome);
                repetition.passed = outcome == EvalOutcome::Passed;
            }
            case.pass_rate = pass_rate(case.repetitions.iter().map(|rep| rep.passed));
        }
        if variant.cases.iter().all(|case| case.repetitions.is_empty()) {
            continue;
        }
        let corrected = pass_rate(
            variant
                .cases
                .iter()
                .flat_map(|case| &case.repetitions)
                .map(|rep| rep.passed),
        );
        if corrected < variant.pass_rate {
            // The suite's weights may be gone, so the score loses the share of its false passes.
            variant.score.overall *= corrected / variant.pass_rate;
            variant.score.correctness = corrected;
        }
        variant.pass_rate = corrected;
    }
    let outcome = run.effective_outcome();
    run.outcome = Some(outcome);
    run.passed = outcome == EvalOutcome::Passed;
}

/// Compare one or more run results.
///
/// A variant id found in several runs keeps only the figures of the last of those runs. The
/// diagnostics say so, and name variants that cannot be judged and a missing counterpart.
#[must_use]
pub fn compare_runs(runs: &[EvalRunResult]) -> EvalComparisonReport {
    let mut by_variant: BTreeMap<String, EvalComparisonVariant> = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut warn = |message| {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Warning,
            message,
        });
    };
    for run in runs {
        for variant in &run.variants {
            let outcomes = variant.outcome_counts();
            let replaced = by_variant.insert(
                variant.variant_id.clone(),
                EvalComparisonVariant {
                    variant_id: variant.variant_id.clone(),
                    pass_rate: variant.pass_rate,
                    outcomes,
                    overall_score: variant.score.overall,
                    measurements: variant.measurements.clone(),
                },
            );
            if replaced.is_some() {
                warn(format!(
                    "variant {} is in several runs; its figures are those of run {}",
                    variant.variant_id, run.manifest.run_id
                ));
            }
            if outcomes.without_verdict() > 0 {
                warn(format!(
                    "variant {} in run {} has repetitions without a verdict: {outcomes}",
                    variant.variant_id, run.manifest.run_id
                ));
            }
        }
    }
    let variants = by_variant.into_values().collect::<Vec<_>>();
    if variants.len() < 2 {
        warn("no baseline: there is no second variant to compare with".to_owned());
    }
    let winner = variants
        .iter()
        .filter(|variant| variant.outcomes.passed > 0)
        .max_by(|left, right| left.overall_score.total_cmp(&right.overall_score))
        .map(|variant| variant.variant_id.clone());
    EvalComparisonReport {
        run_ids: runs.iter().map(|run| run.manifest.run_id.clone()).collect(),
        winner,
        variants,
        diagnostics,
    }
}

/// Render a comparison report as Markdown.
#[must_use]
pub fn render_comparison_markdown(report: &EvalComparisonReport) -> String {
    let mut out = String::from("# Eval Comparison\n\n");
    match &report.winner {
        Some(winner) => out.push_str(&format!("Winner: `{winner}`\n\n")),
        None => out.push_str("Winner: none, no variant has a passed repetition\n\n"),
    }
    out.push_str("| Variant | Results | Pass | Score | Avg Wall | Avg Tokens | Tool Calls/Rep | Tool Errors | Diff Bytes |\n");
    out.push_str("|---|---|---:|---:|---:|---:|---:|---:|---:|\n");
    for variant in &report.variants {
        let value = |name: &str| variant.measurements.get(name).copied();
        out.push_str(&format!(
            "| {} | {} | {:.2}% | {:.3} | {} | {} | {} | {} | {} |\n",
            variant.variant_id,
            variant.outcomes,
            variant.pass_rate * 100.0,
            variant.overall_score,
            or_na(value("wall_time_ms"), format_duration_ms),
            or_na(value("total_tokens"), format_number),
            or_na(value("tool_call_count"), format_tenths),
            or_na(value("tool_error_count"), format_tenths),
            or_na(value("diff_bytes"), format_number),
        ));
    }
    if !report.diagnostics.is_empty() {
        out.push_str("\n## Diagnostics\n\n");
        for diagnostic in &report.diagnostics {
            out.push_str(&format!(
                "* {:?}: {}\n",
                diagnostic.severity, diagnostic.message
            ));
        }
    }
    out
}

/// Render full run comparison Markdown with per-case details.
#[must_use]
pub fn render_runs_comparison_markdown(runs: &[EvalRunResult]) -> String {
    let report = compare_runs(runs);
    let mut out = render_comparison_markdown(&report);
    out.push_str("\n## Case Matrix\n\n");
    out.push_str("| Run | Variant | Case | Results | Pass rate | Avg wall ms | Wall stddev | Avg tokens | Tool calls | Flaky | Diff variance |\n|---|---|---|---|---:|---:|---:|---:|---:|---|---|\n");
    for run in runs {
        for variant in &run.variants {
            for case in &variant.cases {
                let reps = case.repetitions.iter().collect::<Vec<_>>();
                let metrics = average_measurements(&reps);
                let wall_values = reps
                    .iter()
                    .filter_map(|rep| rep.measurements.get("wall_time_ms").copied())
                    .collect::<Vec<_>>();
                let wall_stddev = (!wall_values.is_empty()).then(|| stddev(&wall_values));
                let outcomes = case.outcome_counts();
                let flaky = outcomes
                    .verdict_pass_rate()
                    .is_some_and(|rate| rate > 0.0 && rate < 1.0);
                let value = |name: &str| or_na(metrics.get(name).copied(), format_hundredths);
                let diff_variance = diff_hash_count(&run.manifest.output_dir, &reps);
                out.push_str(&format!(
                    "| {} | {} | {} | {outcomes} | {:.2}% | {} | {} | {} | {} | {} | {} |\n",
                    run.manifest.run_id,
                    variant.variant_id,
                    case.case_id,
                    case.pass_rate * 100.0,
                    value("wall_time_ms"),
                    or_na(wall_stddev, format_hundredths),
                    value("total_tokens"),
                    value("tool_call_count"),
                    if flaky { "yes" } else { "no" },
                    diff_variance,
                ));
            }
        }
    }
    out.push_str("\n## Artifact Roots\n\n");
    for run in runs {
        out.push_str(&format!(
            "* `{}`: `{}`\n",
            run.manifest.run_id,
            display_from_current_dir(&run.manifest.output_dir)
        ));
    }
    out.push_str("\n## Repetition Artifacts\n\n");
    for run in runs {
        for variant in &run.variants {
            for case in &variant.cases {
                for repetition in &case.repetitions {
                    out.push_str(&format!(
                        "* `{}` / `{}` / `{}` / rep {}: {}\n",
                        run.manifest.run_id,
                        variant.variant_id,
                        case.case_id,
                        repetition.repetition,
                        artifact_links(repetition)
                    ));
                }
            }
        }
    }
    out
}

fn diff_hash_count(run_dir: &Path, repetitions: &[&EvalRepetitionResult]) -> usize {
    let mut hashes = std::collections::BTreeSet::new();
    for repetition in repetitions {
        for artifact in &repetition.artifacts {
            if artifact.kind == "diff" {
                let path = if artifact.path.is_absolute() {
                    artifact.path.clone()
                } else {
                    run_dir.join(&artifact.path)
                };
                if let Ok(text) = fs::read_to_string(path) {
                    hashes.insert(stable_text_hash(&text));
                }
            }
        }
    }
    hashes.len()
}

fn artifact_links(repetition: &EvalRepetitionResult) -> String {
    if repetition.artifacts.is_empty() {
        return "no artifacts".to_string();
    }
    repetition
        .artifacts
        .iter()
        .map(|artifact| {
            let path = artifact_path(repetition, artifact);
            format!("[{}]({})", artifact.kind, display_from_current_dir(path))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn stable_text_hash(value: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn stddev(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let variance = values
        .iter()
        .map(|value| {
            let delta = value - mean;
            delta * delta
        })
        .sum::<f64>()
        / values.len() as f64;
    variance.sqrt()
}

/// Write a comparison report.
///
/// # Errors
///
/// Returns an error when writing fails.
pub fn write_comparison_report(
    report: &EvalComparisonReport,
    output: impl AsRef<Path>,
) -> Result<(), EvalError> {
    write_json(output, report)
}

/// Create or update a suite baseline sidecar, `<output_root>/baselines/<suite_id>.json`.
///
/// `run_path` is stored as given, so a relative one resolves against the working directory of a
/// later [`regression_report`].
///
/// # Errors
///
/// Returns an error when reading or writing fails.
pub fn set_baseline(
    output_root: impl AsRef<Path>,
    run_path: impl AsRef<Path>,
) -> Result<EvalBaseline, EvalError> {
    let run = load_run_result(&run_path)?;
    let baseline = EvalBaseline {
        suite_id: run.manifest.suite_id,
        run_id: run.manifest.run_id,
        run_path: run_path.as_ref().to_path_buf(),
    };
    let dir = output_root.as_ref().join("baselines");
    fs::create_dir_all(&dir)?;
    write_json(dir.join(format!("{}.json", baseline.suite_id)), &baseline)?;
    Ok(baseline)
}

/// Report regressions for a candidate run against a baseline.
///
/// `baseline_path` is a baseline sidecar or a run's `summary.json`, not a run directory. Pass rates
/// are compared over the repetitions with a verdict. What could not be compared, such as a variant
/// without a baseline or a limited metric that one side lacks, is named in the diagnostics and
/// keeps the report from passing.
///
/// The limits come from the suite snapshot in the `output_dir` that the candidate's manifest
/// records. When it cannot be read there, such as after the run was moved, the default limits apply
/// without a diagnostic.
///
/// # Errors
///
/// Returns an error when inputs cannot be read or parsed.
pub fn regression_report(
    baseline_path: impl AsRef<Path>,
    candidate_path: impl AsRef<Path>,
) -> Result<EvalRegressionReport, EvalError> {
    let baseline_text = fs::read_to_string(&baseline_path)?;
    let baseline_run = match serde_json::from_str::<EvalBaseline>(&baseline_text) {
        Ok(baseline) => load_run_result(baseline.run_path)?,
        Err(_) => parse_run_result(&baseline_text)?,
    };
    let candidate = load_run_result(candidate_path)?;
    let config = load_suite_snapshot_from_run(&candidate).map_or_default(|suite| suite.regression);
    Ok(regressions(&baseline_run, &candidate, &config))
}

fn regressions(
    baseline_run: &EvalRunResult,
    candidate: &EvalRunResult,
    config: &bcode_eval_models::EvalRegressionConfig,
) -> EvalRegressionReport {
    let mut diagnostics = Vec::new();
    let mut unknown = false;
    let mut compared = false;
    let warning = |message| EvalDiagnostic {
        severity: EvalDiagnosticSeverity::Warning,
        message,
    };
    for base_variant in &baseline_run.variants {
        if !candidate
            .variants
            .iter()
            .any(|variant| variant.variant_id == base_variant.variant_id)
        {
            unknown = true;
            diagnostics.push(warning(format!(
                "variant {} of the baseline is missing from the candidate",
                base_variant.variant_id
            )));
        }
    }
    for candidate_variant in &candidate.variants {
        let id = &candidate_variant.variant_id;
        let Some(base_variant) = baseline_run
            .variants
            .iter()
            .find(|variant| variant.variant_id == *id)
        else {
            unknown = true;
            diagnostics.push(warning(format!(
                "variant {id} has no baseline and was not compared"
            )));
            continue;
        };
        for (run, variant) in [("baseline", base_variant), ("candidate", candidate_variant)] {
            let outcomes = variant.outcome_counts();
            if outcomes.without_verdict() > 0 {
                unknown = true;
                diagnostics.push(warning(format!(
                    "variant {id} of the {run} has repetitions without a verdict: {outcomes}"
                )));
            }
        }
        // Repetitions without a verdict are neither a pass nor a regression.
        let rates = base_variant
            .outcome_counts()
            .verdict_pass_rate()
            .zip(candidate_variant.outcome_counts().verdict_pass_rate());
        let Some((base_rate, rate)) = rates else {
            unknown = true;
            diagnostics.push(warning(format!(
                "variant {id} was not compared: one side has no repetition with a verdict"
            )));
            continue;
        };
        compared = true;
        if let Some(min_pass_rate) = config.min_pass_rate
            && rate < min_pass_rate
        {
            diagnostics.push(EvalDiagnostic {
                severity: EvalDiagnosticSeverity::Error,
                message: format!(
                    "variant {id} pass rate {:.2}% is below threshold {:.2}%",
                    rate * 100.0,
                    min_pass_rate * 100.0
                ),
            });
        }
        if rate < base_rate && config.fail_on_new_failure {
            diagnostics.push(EvalDiagnostic {
                severity: EvalDiagnosticSeverity::Error,
                message: format!(
                    "variant {id} pass rate regressed from {:.2}% to {:.2}%",
                    base_rate * 100.0,
                    rate * 100.0
                ),
            });
        }
        if candidate_variant.score.overall < base_variant.score.overall {
            diagnostics.push(warning(format!(
                "variant {id} score decreased from {:.3} to {:.3}",
                base_variant.score.overall, candidate_variant.score.overall
            )));
        }
        for (metric, limit) in [
            ("total_tokens", config.max_token_increase_percent),
            ("wall_time_ms", config.max_latency_increase_percent),
        ] {
            let Some(limit) = limit else { continue };
            let baseline = &base_variant.measurements;
            let candidate = &candidate_variant.measurements;
            match metric_increase_percent(metric, baseline, candidate) {
                Ok(Some(increase)) if increase > limit => diagnostics.push(EvalDiagnostic {
                    severity: EvalDiagnosticSeverity::Error,
                    message: format!(
                        "variant {id} metric {metric} increased by {increase:.2}% from {:.2} to {:.2}; limit {limit:.2}%",
                        baseline[metric], candidate[metric]
                    ),
                }),
                Ok(_) => {}
                Err(reason) => {
                    unknown = true;
                    diagnostics.push(warning(format!(
                        "variant {id} metric {metric} was not compared: {reason}"
                    )));
                }
            }
        }
    }
    let regressed = diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == EvalDiagnosticSeverity::Error);
    if !compared {
        diagnostics.push(warning(
            "no baseline: no variant of the candidate could be compared".to_owned(),
        ));
    }
    EvalRegressionReport {
        baseline_run_id: baseline_run.manifest.run_id.clone(),
        candidate_run_id: candidate.manifest.run_id.clone(),
        regressed,
        outcome: Some(if regressed {
            EvalOutcome::Failed
        } else if unknown || !compared {
            EvalOutcome::NotMeasured
        } else {
            EvalOutcome::Passed
        }),
        diagnostics,
    }
}

fn load_suite_snapshot_from_run(run: &EvalRunResult) -> Result<EvalSuite, EvalError> {
    let suite_path = run.manifest.output_dir.join("suite.snapshot.toml");
    let suite = toml::from_str::<EvalSuite>(&fs::read_to_string(suite_path)?)?;
    Ok(suite)
}

/// The increase of a limited metric over the baseline, or `None` when there is nothing to limit.
///
/// # Errors
///
/// Returns the reason when the limit applies and cannot be checked.
fn metric_increase_percent(
    metric: &str,
    baseline: &EvalMeasurementSet,
    candidate: &EvalMeasurementSet,
) -> Result<Option<f64>, String> {
    let sides = [("baseline", baseline), ("candidate", candidate)];
    let (Some(before), Some(after)) = (baseline.get(metric), candidate.get(metric)) else {
        // Only a model session uses tokens. A command records none, and they are no gap.
        let applies = metric != "total_tokens"
            || sides.iter().any(|(_, values)| {
                values.contains_key(metric) || values.contains_key("session_event_count")
            });
        if !applies {
            return Ok(None);
        }
        let reasons = sides
            .iter()
            .filter(|(_, values)| !values.contains_key(metric))
            .map(|(side, values)| {
                if metric == "wall_time_ms" && values.contains_key(JUDGED_WALL_TIME) {
                    format!("the value of the {side} is an older one that includes judging")
                } else {
                    format!("the {side} has no value")
                }
            })
            .collect::<Vec<_>>();
        return Err(reasons.join(" and "));
    };
    if *before > 0.0 {
        Ok(Some((after - before) / before * 100.0))
    } else if *after > 0.0 {
        Err("the baseline value is zero".to_owned())
    } else {
        Ok(Some(0.0))
    }
}

fn aggregate_variant(
    suite: &EvalSuite,
    variant: &EvalVariant,
    cases: Vec<EvalCaseRunResult>,
) -> EvalVariantRunResult {
    let repetitions = cases
        .iter()
        .flat_map(|case| case.repetitions.iter())
        .collect::<Vec<_>>();
    let pass_rate = pass_rate(repetitions.iter().map(|rep| rep.passed));
    let measurements = average_measurements(&repetitions);
    let not_run = repetition::not_run(
        suite,
        &repetitions
            .iter()
            .map(|rep| (rep.case_id.as_str(), rep.repetition))
            .collect(),
    );
    let correctness = pass_rate;
    // A value nobody measured earns no credit.
    let inverse_metric = |name: &str, target| {
        measurements
            .get(name)
            .map_or(0.0, |value| inverse_score(*value, target))
    };
    let speed = inverse_metric("wall_time_ms", 60_000.0);
    let efficiency = metric_efficiency_score(suite, &measurements)
        .unwrap_or_else(|| inverse_metric("diff_bytes", 50_000.0));
    let stability = if repetitions
        .iter()
        .any(|rep| rep.effective_outcome().is_verdict())
    {
        1.0 - pass_rate_variance(&cases)
    } else {
        0.0
    };
    // The legacy numeric score contract has no unknown variant. Cost-weighted
    // suites are rejected at validation; this placeholder earns no cost credit.
    let cost = 0.0;
    let mut overall = suite.score.correctness.mul_add(
        correctness,
        suite.score.efficiency.mul_add(
            efficiency,
            suite.score.speed.mul_add(
                speed,
                suite
                    .score
                    .cost
                    .mul_add(cost, suite.score.stability * stability),
            ),
        ),
    );
    if suite.score.correctness_required && correctness < 1.0 {
        overall *= correctness;
    }
    EvalVariantRunResult {
        variant_id: variant.id.clone(),
        cases,
        not_run,
        pass_rate,
        measurements,
        score: bcode_eval_models::EvalScore {
            correctness,
            efficiency,
            speed,
            cost,
            stability,
            overall,
        },
    }
}

/// Create the directory of a run, refusing one that an earlier run already filled.
fn create_run_dir(output_dir: &Path) -> Result<(), EvalError> {
    fs::create_dir_all(output_dir)?;
    if fs::read_dir(output_dir)?.next().is_some() {
        return Err(EvalError::Validation(format!(
            "run already exists: {}; remove it or choose another run id",
            display_from_current_dir(output_dir)
        )));
    }
    Ok(())
}

fn prepare_workspace(
    suite: &EvalSuite,
    suite_dir: &Path,
    rep_dir: &Path,
    case: &EvalCase,
) -> Result<PathBuf, EvalError> {
    let workspace = rep_dir.join("workspace");
    fs::create_dir_all(&workspace)?;
    match suite.run.isolation {
        EvalIsolation::EmptyTemp => {}
        EvalIsolation::TempCopy => {
            if let Some(fixture) = &case.fixture {
                copy_dir_all(&suite_dir.join(fixture), &workspace)?;
                // A linked worktree or a submodule has a file here that leads to its repository.
                let link = workspace.join(".git");
                if link.is_file() {
                    fs::remove_file(link)?;
                }
                initialize_workspace_git(&workspace, rep_dir);
            }
        }
        EvalIsolation::InPlace => {
            if let Some(fixture) = &case.fixture {
                return Ok(suite_dir.join(fixture));
            }
        }
    }
    Ok(workspace)
}

fn copy_dir_all(source: &Path, destination: &Path) -> Result<(), EvalError> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dest = destination.join(entry.file_name());
        if ty.is_dir() {
            fs::create_dir_all(&dest)?;
            copy_dir_all(&entry.path(), &dest)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

/// The variables with which Git tells the commands it starts, such as hooks, which repository to
/// use. With one of them a command would act on that repository instead of its workspace.
const GIT_REPOSITORY_VARIABLES: [&str; 9] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// The directory above which Git does not look for a repository.
///
/// The output directory usually lies in the caller's checkout, so Git would find that from a
/// workspace without a repository. Git always looks in the directory where it starts, so the
/// directory of the variant is the ceiling, not that of the repetition, where a command can start
/// too. It has no effect on a fixture used in place, which lies elsewhere.
const GIT_CEILING: &str = "GIT_CEILING_DIRECTORIES";

/// A command that does not inherit the caller's Git repository.
fn command_without_repository(program: &str) -> Command {
    let mut command = Command::new(program);
    for variable in GIT_REPOSITORY_VARIABLES {
        command.env_remove(variable);
    }
    command
}

/// A git command that acts on `workspace` whatever repository the environment names, as it does
/// below a git hook.
fn workspace_git(workspace: &Path) -> Command {
    let mut command = command_without_repository("git");
    command.current_dir(workspace);
    command
}

fn initialize_workspace_git(workspace: &Path, rep_dir: &Path) {
    if workspace.join(".git").exists() {
        return;
    }
    if remaining_execution_budget(true).is_some() {
        for (label, args) in [
            ("git-init", vec!["init", "--quiet"]),
            ("git-add", vec!["add", "."]),
            (
                "git-commit",
                vec![
                    "-c",
                    "user.name=Bcode Eval",
                    "-c",
                    "user.email=eval@example.invalid",
                    "commit",
                    "--quiet",
                    "--message",
                    "eval fixture baseline",
                ],
            ),
        ] {
            let mut command = workspace_git(workspace);
            command.args(args);
            if !matches!(
                process::bounded_command(
                    command,
                    budget_allowance(Duration::from_secs(15), false),
                    rep_dir,
                    label
                ),
                Ok((Some(0), false, _, _))
            ) {
                return;
            }
        }
        return;
    }
    if workspace.join(".git").exists() {
        return;
    }
    let init = workspace_git(workspace).args(["init", "--quiet"]).status();
    let Ok(status) = init else {
        return;
    };
    if !status.success() {
        return;
    }
    let _ = workspace_git(workspace).args(["add", "."]).status();
    let _ = workspace_git(workspace)
        .args(["commit", "--quiet", "--message", "eval fixture baseline"])
        .env("GIT_AUTHOR_NAME", "Bcode Eval")
        .env("GIT_AUTHOR_EMAIL", "eval@example.invalid")
        .env("GIT_COMMITTER_NAME", "Bcode Eval")
        .env("GIT_COMMITTER_EMAIL", "eval@example.invalid")
        .status();
}

/// The changes inside `workspace`.
///
/// A workspace below `rep_dir` belongs to the run alone. Unless it is a repository itself, its whole
/// contents are the change: a repository around the output directory has nothing to do with it. A
/// fixture that is used in place is compared with the repository that holds it.
fn git_diff(workspace: &Path, rep_dir: &Path) -> Result<String, EvalError> {
    let isolated = workspace.starts_with(rep_dir);
    let budget = remaining_execution_budget(true);
    if isolated && !workspace.join(".git").exists() && budget.is_none_or(|left| !left.is_zero()) {
        return directory_diff_snapshot(workspace);
    }
    let mut command = workspace_git(workspace);
    command.args(["diff", "--no-ext-diff", "--", "."]);
    if isolated {
        // A damaged repository in the workspace must not lead git to one around it.
        command.env(GIT_CEILING, rep_dir);
    }
    if budget.is_some() {
        let (code, expired, stdout, _) =
            process::bounded_command(command, Duration::from_secs(15), rep_dir, "git-diff")?;
        if code == Some(0) && !expired {
            return Ok(String::from_utf8_lossy(&stdout).into_owned());
        }
        return Err(EvalError::Validation(
            "budgeted diff unavailable; artifacts retained".into(),
        ));
    }
    match command.output() {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        _ => directory_diff_snapshot(workspace),
    }
}

fn directory_diff_snapshot(workspace: &Path) -> Result<String, EvalError> {
    let mut text = String::new();
    collect_file_snapshot(workspace, workspace, &mut text)?;
    Ok(text)
}

fn collect_file_snapshot(root: &Path, current: &Path, text: &mut String) -> Result<(), EvalError> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        if path.file_name() == Some(OsStr::new(".git")) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            collect_file_snapshot(root, &path, text)?;
        } else if entry.file_type()?.is_file() {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            text.push_str(&format!("--- {}\n", display_from_current_dir(relative)));
            let mut file = File::open(&path)?;
            let mut contents = String::new();
            let _ = file.read_to_string(&mut contents);
            text.push_str(&contents);
            if !contents.ends_with('\n') {
                text.push('\n');
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
struct DiffStats {
    files_changed: usize,
    additions: usize,
    deletions: usize,
}

fn diff_stats(diff: &str) -> DiffStats {
    let mut stats = DiffStats::default();
    for line in diff.lines() {
        if line.starts_with("diff --git") {
            stats.files_changed += 1;
        } else if line.starts_with('+') && !line.starts_with("+++") {
            stats.additions += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            stats.deletions += 1;
        }
    }
    stats
}

fn regex_target(target: EvalRegexTarget, rep_dir: &Path, diff: &str) -> Result<String, EvalError> {
    let read = |name: &str| {
        fs::read(rep_dir.join(name))
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .map_err(|error| {
                EvalError::Validation(format!("regex target {name} could not be read: {error}"))
            })
    };
    Ok(match target {
        EvalRegexTarget::Stdout => read("stdout.log")?,
        EvalRegexTarget::Stderr => read("stderr.log")?,
        EvalRegexTarget::Diff => diff.to_string(),
        EvalRegexTarget::Output => read("stdout.log")? + &read("stderr.log")?,
    })
}

fn render_template(
    template: &str,
    suite: &EvalSuite,
    case: &EvalCase,
    variant: &EvalVariant,
    repetition: u32,
    workspace: &Path,
    artifact_dir: &Path,
    prompt: &str,
) -> String {
    template
        .replace("{{suite_id}}", &shell_escape(&suite.id))
        .replace("{{case_id}}", &shell_escape(&case.id))
        .replace("{{variant_id}}", &shell_escape(&variant.id))
        .replace("{{repetition}}", &repetition.to_string())
        .replace(
            "{{workspace}}",
            &shell_escape(&workspace.display().to_string()),
        )
        .replace(
            "{{artifact_dir}}",
            &shell_escape(&artifact_dir.display().to_string()),
        )
        .replace("{{prompt}}", &shell_escape(prompt))
}

fn rendered_prompt(case: &EvalCase, variant: &EvalVariant) -> String {
    let mut prompt = String::new();
    if let Some(prefix) = &variant.prompt_overlay.prefix {
        prompt.push_str(prefix);
        prompt.push('\n');
    }
    if let Some(case_prompt) = &case.prompt {
        prompt.push_str(case_prompt);
    }
    if let Some(suffix) = &variant.prompt_overlay.suffix {
        prompt.push('\n');
        prompt.push_str(suffix);
    }
    prompt
}

/// A shell command of a suite. It finds no repository of the caller, unless the suite names one.
fn shell_command(command: &str, rep_dir: &Path) -> Command {
    let mut shell = command_without_repository("sh");
    shell
        .arg("-c")
        .arg(command)
        .env(GIT_CEILING, variant_artifact_dir(rep_dir));
    shell
}

fn shell_escape(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn capture_environment() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if let Ok(output) = Command::new("git").args(["rev-parse", "HEAD"]).output()
        && output.status.success()
    {
        env.insert(
            "git_head".into(),
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        );
    }
    if let Ok(cwd) = std::env::current_dir() {
        env.insert("cwd".into(), cwd.display().to_string());
    }
    env
}

fn append_event<T: Serialize>(run_dir: &Path, source: &str, payload: &T) -> Result<(), EvalError> {
    append_jsonl(
        &run_dir.join("events.jsonl"),
        &EvalObservation {
            unix_ms: unix_ms(),
            source: source.into(),
            payload: serde_json::to_value(payload)?,
        },
    )
}

fn append_observation(rep_dir: &Path, observation: &EvalObservation) -> Result<(), EvalError> {
    append_jsonl(&rep_dir.join("observations.jsonl"), observation)
}

fn append_jsonl<T: Serialize>(path: &Path, value: &T) -> Result<(), EvalError> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{}", serde_json::to_string(value)?)?;
    Ok(())
}

fn write_json(path: impl AsRef<Path>, value: &impl Serialize) -> Result<(), EvalError> {
    fs::write(path, serde_json::to_string_pretty(value)?)?;
    Ok(())
}

/// Render a rich Markdown summary for one completed eval run.
#[must_use]
pub fn render_summary_markdown(result: &EvalRunResult) -> String {
    let suite = load_suite_snapshot_from_run(result).ok();
    let pricing = suite
        .as_ref()
        .map_or_else(BTreeMap::new, pricing_table_from_suite);
    let variant_models = suite
        .as_ref()
        .map_or_else(BTreeMap::new, variant_model_table_from_suite);
    let baseline = best_variant(result).map(|variant| variant.variant_id.as_str());
    let mut out = format!("# Eval Run {}\n\n", result.manifest.run_id);
    out.push_str(&format!("Suite: `{}`\n\n", result.manifest.suite_id));
    out.push_str(&format!(
        "Result: `{}` ({})\n\n",
        result.effective_outcome(),
        result.outcome_counts()
    ));
    push_problems(&mut out, result);
    out.push_str("## Variant Overview\n\n");
    out.push_str("| Variant | Results | Pass | Score | Reps | Avg Wall | Avg Agent | Avg Tokens | Total Tokens | Est Cost | Tool Calls/Rep | Tool Errors | Permission Prompts |\n");
    out.push_str("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
    for variant in &result.variants {
        let metrics = VariantReportMetrics::from_variant(variant, &pricing, &variant_models);
        out.push_str(&format!(
            "| {} | {} | {:.2}% | {:.3} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            variant.variant_id,
            variant.outcome_counts(),
            variant.pass_rate * 100.0,
            variant.score.overall,
            metrics.repetitions,
            or_na(metrics.avg_wall_ms, format_duration_ms),
            or_na(metrics.avg_agent_ms, format_duration_ms),
            or_na(metrics.avg_total_tokens, format_number),
            or_na(metrics.total_tokens, format_number),
            format_cost(metrics.estimated_cost),
            or_na(metrics.avg_tool_calls, format_tenths),
            or_na(metrics.tool_errors, format_integer),
            or_na(metrics.permission_prompts, format_integer),
        ));
    }

    if !result.comparisons.is_empty() {
        out.push_str("\n## Comparisons\n\n");
        out.push_str("| Comparison | Metric | Variant | Baseline | Ratio | Required | Result |\n");
        out.push_str("|---|---|---|---|---:|---|---|\n");
        for comparison in &result.comparisons {
            out.push_str(&format!(
                "| {} | `{}` | {} | {} | {} | {} | {} |\n",
                comparison.id,
                comparison.metric,
                comparison.variant,
                comparison.baseline_variant,
                comparison
                    .ratio
                    .map_or_else(|| "n/a".to_string(), |ratio| format!("{ratio:.3}")),
                if comparison.required { "yes" } else { "no" },
                comparison.effective_outcome(),
            ));
        }
    }

    out.push_str("\n## Efficiency Deltas\n\n");
    if baseline.is_none() {
        out.push_str("No baseline: no variant has a passed repetition.\n");
    }
    if let Some(baseline) = baseline {
        out.push_str(&format!("Baseline: `{baseline}`\n\n"));
        out.push_str("| Variant | Score Δ | Token Δ | Cost Δ | Latency Δ | Tool Call Δ |\n");
        out.push_str("|---|---:|---:|---:|---:|---:|\n");
        if let Some(base_variant) = result
            .variants
            .iter()
            .find(|variant| variant.variant_id == baseline)
        {
            let base = VariantReportMetrics::from_variant(base_variant, &pricing, &variant_models);
            for variant in &result.variants {
                let metrics =
                    VariantReportMetrics::from_variant(variant, &pricing, &variant_models);
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} |\n",
                    variant.variant_id,
                    format_signed_delta(variant.score.overall - base_variant.score.overall, 3),
                    format_optional_percent_delta(metrics.avg_total_tokens, base.avg_total_tokens),
                    format_optional_percent_delta(metrics.estimated_cost, base.estimated_cost),
                    format_optional_percent_delta(metrics.avg_wall_ms, base.avg_wall_ms),
                    or_na(
                        metrics
                            .avg_tool_calls
                            .zip(base.avg_tool_calls)
                            .map(|(value, base)| value - base),
                        |delta| format_signed_delta(delta, 1)
                    ),
                ));
            }
        }
    }

    out.push_str("\nCost estimates require complete per-attempt usage and supported pricing buckets; n/a is unknown, not zero. Token sums are observed subtotals, not proof of complete usage. Cost-weighted scoring is unsupported.\n");
    out.push_str("\n## Token and Cost Breakdown\n\n");
    out.push_str("| Variant | Model | Input | Cached Input | Output | Reasoning | Total | Est Cost | Pricing |\n");
    out.push_str("|---|---|---:|---:|---:|---:|---:|---:|---|\n");
    for variant in &result.variants {
        let metrics = VariantReportMetrics::from_variant(variant, &pricing, &variant_models);
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            variant.variant_id,
            metrics.model.as_deref().unwrap_or("unknown"),
            or_na(metrics.input_tokens, format_number),
            or_na(metrics.cached_input_tokens, format_number),
            or_na(metrics.output_tokens, format_number),
            or_na(metrics.reasoning_tokens, format_number),
            or_na(metrics.total_tokens, format_number),
            format_cost(metrics.estimated_cost),
            if metrics.pricing_available {
                "configured"
            } else {
                "unavailable"
            },
        ));
    }
    if pricing.is_empty() {
        out.push_str("\n> Cost is unavailable because no eval pricing metadata was found. Add suite metadata pricing entries to estimate dollars.\n");
    }

    out.push_str("\n## Case Breakdown\n\n");
    out.push_str("| Case | Variant | Results | Pass | Reps | Avg Wall | Avg Tokens | Tool Calls/Rep | Tool Errors | Diff Variants |\n");
    out.push_str("|---|---|---|---:|---:|---:|---:|---:|---:|---:|\n");
    for variant in &result.variants {
        for case in &variant.cases {
            let reps = case.repetitions.iter().collect::<Vec<_>>();
            let avg = average_measurements(&reps);
            out.push_str(&format!(
                "| {} | {} | {} | {:.2}% | {} | {} | {} | {} | {} | {} |\n",
                case.case_id,
                variant.variant_id,
                case.outcome_counts(),
                case.pass_rate * 100.0,
                case.repetitions.len(),
                or_na(avg.get("wall_time_ms").copied(), format_duration_ms),
                or_na(avg.get("total_tokens").copied(), format_number),
                or_na(avg.get("tool_call_count").copied(), format_tenths),
                or_na(sum_metric(&reps, "tool_error_count"), format_integer),
                diff_hash_count(&result.manifest.output_dir, &reps),
            ));
        }
    }

    out.push_str("\n## Tool Usage\n\n");
    let tool_metrics = tool_metric_names(result);
    if tool_metrics.is_empty() {
        out.push_str("No tool-call metrics recorded.\n");
    } else {
        out.push_str("| Variant | Total Tool Calls | Tool Errors |");
        for tool in &tool_metrics {
            out.push_str(&format!(
                " {} |",
                tool.trim_start_matches("tool_call_count.")
            ));
        }
        out.push_str("\n|---|---:|---:");
        for _ in &tool_metrics {
            out.push_str("|---:");
        }
        out.push_str("|\n");
        for variant in &result.variants {
            let reps = variant_repetitions(variant);
            out.push_str(&format!(
                "| {} | {} | {} |",
                variant.variant_id,
                or_na(sum_metric(&reps, "tool_call_count"), format_integer),
                or_na(sum_metric(&reps, "tool_error_count"), format_integer),
            ));
            for tool in &tool_metrics {
                out.push_str(&format!(
                    " {} |",
                    or_na(sum_metric(&reps, tool), format_integer)
                ));
            }
            out.push('\n');
        }
    }

    out.push_str("\n## Outliers\n\n");
    for (label, metric_name) in [
        ("Slowest repetition", "wall_time_ms"),
        ("Most tokens", "total_tokens"),
        ("Most tool errors", "tool_error_count"),
    ] {
        if let Some((variant, case, repetition, value)) = max_repetition_metric(result, metric_name)
        {
            out.push_str(&format!(
                "* {label}: `{variant}` / `{case}` / rep {} — {} — {}\n",
                repetition.repetition,
                format_metric_value(metric_name, value),
                artifact_links(repetition),
            ));
        }
    }

    out.push_str("\n## Repetition Artifacts\n\n");
    for variant in &result.variants {
        for case in &variant.cases {
            for repetition in &case.repetitions {
                out.push_str(&format!(
                    "* `{}` / `{}` / rep {} — {} — {}\n",
                    variant.variant_id,
                    case.case_id,
                    repetition.repetition,
                    repetition.effective_outcome(),
                    artifact_links(repetition),
                ));
            }
        }
    }
    out
}

/// Name every repetition that did not pass and why, so one bad case is not lost in the rates.
fn push_problems(out: &mut String, result: &EvalRunResult) {
    let mut lines = String::new();
    for variant in &result.variants {
        for repetition in variant.cases.iter().flat_map(|case| &case.repetitions) {
            let outcome = repetition.effective_outcome();
            if outcome == EvalOutcome::Passed {
                continue;
            }
            lines.push_str(&format!(
                "* `{}` / `{}` / rep {} — {outcome}",
                repetition.case_id, variant.variant_id, repetition.repetition
            ));
            if let Some(reason) = repetition::explanation(repetition) {
                lines.push_str(&format!(": {}", one_line(reason)));
            }
            lines.push('\n');
        }
        for planned in &variant.not_run {
            lines.push_str(&format!(
                "* `{}` / `{}` / rep {} — {}: it never ran because the run stopped early\n",
                planned.case_id,
                variant.variant_id,
                planned.repetition,
                EvalOutcome::NotMeasured
            ));
        }
    }
    if !lines.is_empty() {
        out.push_str(&format!("## Problems\n\n{lines}\n"));
    }
}

/// The first non-empty line, bounded so that a tool's whole output does not end up in a report.
fn one_line(text: &str) -> String {
    const LIMIT: usize = 240;
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    line.char_indices()
        .nth(LIMIT)
        .map_or_else(|| line.to_owned(), |(end, _)| format!("{}…", &line[..end]))
}

/// Render a concise terminal summary for one completed eval run.
#[must_use]
pub fn render_terminal_summary(result: &EvalRunResult) -> String {
    let suite = load_suite_snapshot_from_run(result).ok();
    let pricing = suite
        .as_ref()
        .map_or_else(BTreeMap::new, pricing_table_from_suite);
    let variant_models = suite
        .as_ref()
        .map_or_else(BTreeMap::new, variant_model_table_from_suite);
    let winner = best_variant(result).map_or("none", |variant| variant.variant_id.as_str());
    let mut out = format!(
        "result: {} ({})\nwinner: {winner}\n",
        result.effective_outcome(),
        result.outcome_counts()
    );
    for variant in &result.variants {
        let metrics = VariantReportMetrics::from_variant(variant, &pricing, &variant_models);
        out.push_str(&format!(
            "{}: pass={:.2}% ({}) score={:.3} tokens={} avg_tokens={} cost={} avg_wall={} tools/rep={} errors={}\n",
            variant.variant_id,
            variant.pass_rate * 100.0,
            variant.outcome_counts(),
            variant.score.overall,
            or_na(metrics.total_tokens, format_number),
            or_na(metrics.avg_total_tokens, format_number),
            format_cost(metrics.estimated_cost),
            or_na(metrics.avg_wall_ms, format_duration_ms),
            or_na(metrics.avg_tool_calls, format_tenths),
            or_na(metrics.tool_errors, format_integer),
        ));
    }
    for comparison in &result.comparisons {
        out.push_str(&format!(
            "comparison {}: {}{} — {}\n",
            comparison.id,
            comparison.effective_outcome(),
            if comparison.required || comparison.passed {
                ""
            } else {
                " (optional)"
            },
            comparison.detail
        ));
    }
    let mut problems = String::new();
    push_problems(&mut problems, result);
    out.push_str(&problems.replace("## Problems\n\n", "problems:\n"));
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

#[derive(Debug, Clone, Copy, Default)]
struct ModelPricing {
    input: f64,
    cached_input: Option<f64>,
    output: f64,
}

#[derive(Debug, Default)]
struct VariantReportMetrics {
    repetitions: usize,
    model: Option<String>,
    pricing_available: bool,
    avg_wall_ms: Option<f64>,
    avg_agent_ms: Option<f64>,
    avg_total_tokens: Option<f64>,
    total_tokens: Option<f64>,
    input_tokens: Option<f64>,
    cached_input_tokens: Option<f64>,
    output_tokens: Option<f64>,
    reasoning_tokens: Option<f64>,
    estimated_cost: Option<f64>,
    avg_tool_calls: Option<f64>,
    tool_errors: Option<f64>,
    permission_prompts: Option<f64>,
}

impl VariantReportMetrics {
    fn from_variant(
        variant: &EvalVariantRunResult,
        pricing: &BTreeMap<String, ModelPricing>,
        variant_models: &BTreeMap<String, String>,
    ) -> Self {
        let repetitions = variant_repetitions(variant);
        let averages = average_measurements(&repetitions);
        let average = |name: &str| averages.get(name).copied();
        let model = variant_models.get(&variant.variant_id).cloned();
        let input_tokens = sum_metric(&repetitions, "input_tokens");
        let cached_input_tokens = sum_metric(&repetitions, "cached_input_tokens");
        let output_tokens = sum_metric(&repetitions, "output_tokens");
        let reasoning_tokens = sum_metric(&repetitions, "reasoning_tokens");
        let total_tokens = sum_metric(&repetitions, "total_tokens");
        let price = model.as_ref().and_then(|model| pricing.get(model));
        let estimated_cost = price.and_then(|price| {
            if repetitions.is_empty() {
                return None;
            }
            repetitions.iter().try_fold(0.0, |total, repetition| {
                let cost = report_repetition_cost(&repetition.measurements, *price)?;
                let sum = total + cost;
                sum.is_finite().then_some(sum)
            })
        });
        Self {
            repetitions: repetitions.len(),
            model,
            pricing_available: price.is_some(),
            avg_wall_ms: average("wall_time_ms"),
            avg_agent_ms: average("agent_wall_time_ms"),
            avg_total_tokens: average("total_tokens"),
            total_tokens,
            input_tokens,
            cached_input_tokens,
            output_tokens,
            reasoning_tokens,
            estimated_cost,
            avg_tool_calls: average("tool_call_count"),
            tool_errors: sum_metric(&repetitions, "tool_error_count"),
            permission_prompts: sum_metric(&repetitions, "permission_prompt_count"),
        }
    }
}

/// The variant with the highest score among those that passed at least once.
#[must_use]
pub fn best_variant(result: &EvalRunResult) -> Option<&EvalVariantRunResult> {
    result
        .variants
        .iter()
        .filter(|variant| variant.outcome_counts().passed > 0)
        .max_by(|left, right| left.score.overall.total_cmp(&right.score.overall))
}

fn variant_repetitions(variant: &EvalVariantRunResult) -> Vec<&EvalRepetitionResult> {
    variant
        .cases
        .iter()
        .flat_map(|case| case.repetitions.iter())
        .collect()
}

/// Sum a metric over the repetitions that report it; `None` when none does.
fn sum_metric(repetitions: &[&EvalRepetitionResult], metric_name: &str) -> Option<f64> {
    repetitions
        .iter()
        .filter_map(|repetition| repetition.measurements.get(metric_name).copied())
        .reduce(|sum, value| sum + value)
}

/// Format a value, or say that there is none.
fn or_na(value: Option<f64>, format: impl FnOnce(f64) -> String) -> String {
    value.map_or_else(|| "n/a".to_owned(), format)
}

fn tool_metric_names(result: &EvalRunResult) -> Vec<String> {
    let mut metrics = std::collections::BTreeSet::new();
    for variant in &result.variants {
        for repetition in variant
            .cases
            .iter()
            .flat_map(|case| case.repetitions.iter())
        {
            for key in repetition.measurements.keys() {
                if key.starts_with("tool_call_count.") {
                    metrics.insert(key.clone());
                }
            }
        }
    }
    metrics.into_iter().collect()
}

fn max_repetition_metric<'a>(
    result: &'a EvalRunResult,
    metric_name: &str,
) -> Option<(&'a str, &'a str, &'a EvalRepetitionResult, f64)> {
    let mut best = None;
    for variant in &result.variants {
        for case in &variant.cases {
            for repetition in &case.repetitions {
                let Some(value) = repetition.measurements.get(metric_name).copied() else {
                    continue;
                };
                if best.is_none_or(|(_, _, _, best_value)| value > best_value) {
                    best = Some((
                        variant.variant_id.as_str(),
                        case.case_id.as_str(),
                        repetition,
                        value,
                    ));
                }
            }
        }
    }
    best
}

fn variant_model_table_from_suite(suite: &EvalSuite) -> BTreeMap<String, String> {
    suite
        .variants
        .iter()
        .filter_map(|variant| {
            variant
                .model
                .clone()
                .or_else(|| {
                    variant
                        .metadata
                        .get("model")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .map(|model| (variant.id.clone(), model))
        })
        .collect()
}

fn pricing_table_from_suite(suite: &EvalSuite) -> BTreeMap<String, ModelPricing> {
    let mut table = BTreeMap::new();
    for root in [
        suite.metadata.get("pricing"),
        suite
            .metadata
            .get("report")
            .and_then(|value| value.get("pricing")),
    ]
    .into_iter()
    .flatten()
    {
        let Some(models) = root.as_object() else {
            continue;
        };
        for (model, value) in models {
            if let Some(pricing) = model_pricing_from_value(value) {
                table.insert(model.clone(), pricing);
            }
        }
    }
    table
}

fn model_pricing_from_value(value: &serde_json::Value) -> Option<ModelPricing> {
    let rate = |key: &str| {
        value
            .get(key)?
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    let cached_input = if value.get("cached_input_per_million").is_some() {
        Some(rate("cached_input_per_million")?)
    } else {
        None
    };
    Some(ModelPricing {
        input: rate("input_per_million")?,
        cached_input,
        output: rate("output_per_million")?,
    })
}

// This legacy report tariff covers ordinary input, cache reads and output only.
// Missing usage is not zero. Cache writes and separately reported reasoning need
// normalized request pricing provenance; do not guess their billing relationship.
fn report_repetition_cost(metrics: &EvalMeasurementSet, price: ModelPricing) -> Option<f64> {
    let tokens = |key: &str| {
        metrics
            .get(key)
            .copied()
            .filter(|value| value.is_finite() && *value >= 0.0 && value.fract() == 0.0)
    };
    let input = tokens("input_tokens")?;
    let cached = tokens("cached_input_tokens")?;
    let output = tokens("output_tokens")?;
    if cached > input
        || tokens("cache_write_input_tokens")? != 0.0
        || tokens("reasoning_tokens")? != 0.0
    {
        return None;
    }
    let cached_cost = if cached == 0.0 {
        0.0
    } else {
        cached * price.cached_input?
    };
    let cost = f64::mul_add(
        output,
        price.output,
        (input - cached).mul_add(price.input, cached_cost),
    ) / 1_000_000.0;
    cost.is_finite().then_some(cost)
}

fn format_number(value: f64) -> String {
    if value >= 1_000_000.0 {
        format!("{:.2}M", value / 1_000_000.0)
    } else if value >= 1_000.0 {
        format!("{:.1}k", value / 1_000.0)
    } else {
        format!("{value:.0}")
    }
}

fn format_duration_ms(value: f64) -> String {
    if value >= 1_000.0 {
        format!("{:.1}s", value / 1_000.0)
    } else {
        format!("{value:.0}ms")
    }
}

fn format_cost(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".to_string(), |value| format!("${value:.4}"))
}

fn format_signed_delta(value: f64, precision: usize) -> String {
    format!("{value:+.precision$}")
}

fn format_percent_delta(value: f64, baseline: f64) -> String {
    if baseline.abs() <= f64::EPSILON {
        return "n/a".to_string();
    }
    format!("{:+.1}%", ((value - baseline) / baseline) * 100.0)
}

fn format_optional_percent_delta(value: Option<f64>, baseline: Option<f64>) -> String {
    match (value, baseline) {
        (Some(value), Some(baseline)) => format_percent_delta(value, baseline),
        _ => "n/a".to_string(),
    }
}

fn format_integer(value: f64) -> String {
    if value.abs() < 0.5 {
        "0".to_string()
    } else {
        format!("{value:.0}")
    }
}

fn format_tenths(value: f64) -> String {
    format!("{value:.1}")
}

fn format_hundredths(value: f64) -> String {
    format!("{value:.2}")
}

fn format_metric_value(metric_name: &str, value: f64) -> String {
    if metric_name.ends_with("_ms") {
        format_duration_ms(value)
    } else if metric_name.contains("token") {
        format_number(value)
    } else {
        format!("{value:.0}")
    }
}

fn validate_id(kind: &str, id: &str) -> Result<(), EvalError> {
    if id.is_empty()
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(EvalError::Validation(format!(
            "{kind} id must be non-empty and contain only ascii alphanumeric, '-', '_', or '.': {id}"
        )));
    }
    Ok(())
}

fn pass_rate(values: impl IntoIterator<Item = bool>) -> f64 {
    let mut total = 0_u32;
    let mut passed = 0_u32;
    for value in values {
        total += 1;
        if value {
            passed += 1;
        }
    }
    if total == 0 {
        0.0
    } else {
        f64::from(passed) / f64::from(total)
    }
}

/// Average each metric over the repetitions that report it.
///
/// What a repetition recorded before it turned out not to be measured, such as zero tokens, says
/// nothing about the subject, so only the runner's own `eval.` metrics count then.
fn average_measurements(repetitions: &[&EvalRepetitionResult]) -> EvalMeasurementSet {
    let mut sums: BTreeMap<String, (f64, u32)> = BTreeMap::new();
    for repetition in repetitions {
        let measured = repetition.effective_outcome() != EvalOutcome::NotMeasured;
        for (key, value) in &repetition.measurements {
            if !measured && !key.starts_with("eval.") {
                continue;
            }
            let entry = sums.entry(key.clone()).or_default();
            entry.0 += value;
            entry.1 += 1;
        }
    }
    sums.into_iter()
        .map(|(key, (sum, count))| (key, sum / f64::from(count)))
        .collect()
}

fn metric_efficiency_score(suite: &EvalSuite, measurements: &EvalMeasurementSet) -> Option<f64> {
    if suite.score.metrics.is_empty() {
        return None;
    }
    let mut weighted = 0.0;
    let mut total_weight = 0_u32;
    for rule in &suite.score.metrics {
        let Some(value) = measurements.get(&rule.metric).copied() else {
            continue;
        };
        let target = rule
            .target
            .map_or_else(|| value.max(1.0), |target| target as f64);
        let score = match rule.direction {
            EvalMetricDirection::LowerIsBetter => inverse_score(value, target),
            EvalMetricDirection::HigherIsBetter => (value / target).clamp(0.0, 1.0),
        };
        weighted = f64::mul_add(score, f64::from(rule.weight), weighted);
        total_weight = total_weight.saturating_add(rule.weight);
    }
    (total_weight > 0).then_some(weighted / f64::from(total_weight))
}

fn inverse_score(value: f64, target: f64) -> f64 {
    if value <= 0.0 {
        1.0
    } else {
        (1.0 - (value / target)).clamp(0.0, 1.0)
    }
}

fn pass_rate_variance(cases: &[EvalCaseRunResult]) -> f64 {
    if cases.is_empty() {
        return 0.0;
    }
    let mean = cases.iter().map(|case| case.pass_rate).sum::<f64>() / cases.len() as f64;
    cases
        .iter()
        .map(|case| (case.pass_rate - mean).powi(2))
        .sum::<f64>()
        / cases.len() as f64
}

fn diagnostic_if_failed(passed: bool, message: &str) -> Vec<EvalDiagnostic> {
    if passed {
        Vec::new()
    } else {
        vec![EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Error,
            message: message.into(),
        }]
    }
}

fn normalize_patch_for_compare(value: &str) -> String {
    normalize_newlines(value)
        .lines()
        .filter(|line| !line.starts_with("index "))
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn normalize_newlines(value: &str) -> String {
    value.replace("\r\n", "\n")
}

fn default_run_id(suite_id: &str) -> String {
    format!("{}-{suite_id}", unix_ms())
}

fn progress(message: impl AsRef<str>) {
    eprintln!("[eval] {}", message.as_ref());
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

fn relative_artifact(run_dir: &Path, kind: &str, path: &Path) -> EvalArtifactRef {
    EvalArtifactRef {
        kind: kind.into(),
        path: path.strip_prefix(run_dir).unwrap_or(path).to_path_buf(),
    }
}

#[cfg(test)]
mod outcome_tests;

#[cfg(test)]
mod orchestration_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn an_agent_policy_state_loads_with_any_names() {
        let name = "a.b \"c\"\n\u{1b}".to_owned();
        let disabled = [name.clone(), "off".to_owned()].into();
        let allowed = [name.clone()];
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("permissions.toml");
        std::fs::write(
            &path,
            agent_policy_state(&name, &allowed, &disabled).unwrap(),
        )
        .unwrap();
        let agents = bcode_config::load_permissions_state_from(&path).unwrap();
        // An allowed tool wins over a disabled one.
        assert!(agents[&name].tools[&name] && !agents[&name].tools["off"]);
        assert_eq!(agents[&name].permission.read.len(), 1);
        assert_eq!(agents[&name].permission.command.len(), 1);
    }

    #[test]
    fn bare_suite_filename_uses_current_directory_not_empty_parent() {
        let parent = super::parent_dir(std::path::Path::new("suite.toml"));
        assert_eq!(parent, std::path::Path::new("."));
        assert_eq!(
            parent.canonicalize().unwrap(),
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        assert_eq!(
            super::parent_dir(std::path::Path::new("fixtures/suite.toml")),
            std::path::Path::new("fixtures")
        );
    }
    #[test]
    fn history_capture_precedes_exports_without_inventing_receipts() {
        let directory = std::env::temp_dir().join(format!(
            "bcode-history-before-export-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("history.jsonl");
        super::write_session_events_jsonl(&path, &[]).unwrap();
        assert!(path.exists());
        assert!(!path.with_extension("captures.json").exists());
        let summary: serde_json::Value = serde_json::from_slice(
            &std::fs::read(path.with_extension("introspection.json")).unwrap(),
        )
        .unwrap();
        assert_ne!(summary["complete_model_inputs_exported"], true);
        std::fs::write(path.with_extension("captures.json"), b"malformed").unwrap();
        assert!(super::write_session_events_jsonl(&path, &[]).is_err());
        for file in [
            path.clone(),
            path.with_extension("captures.json"),
            path.with_extension("introspection.json"),
            path.with_extension("introspection.jsonl"),
        ] {
            std::fs::remove_file(file).unwrap();
        }
        std::fs::remove_dir(directory).unwrap();
    }
    use super::*;

    fn minimal_suite(extra: &str) -> Result<EvalSuite, EvalError> {
        let base = r#"
schema_version = 1
id = "s"
name = "S"

[[variants]]
id = "cached"
executor = "agent"

[[variants]]
id = "control"
executor = "agent"

[[cases]]
id = "c"
prompt = "hi"

[[cases.judges]]
type = "metric_threshold"
metric = "tool_call_count"
min = 1
"#;
        let suite: EvalSuite = toml::from_str(&format!("{base}\n{extra}"))?;
        validate_suite(&suite)?;
        Ok(suite)
    }

    #[test]
    fn ordinary_command_stops_at_execution_deadline_and_preserves_reconciliation_reserve() {
        let root = tempfile::tempdir().unwrap();
        let mut suite = minimal_suite("").unwrap();
        let variant = &mut suite.variants[0];
        variant.executor = EvalExecutorKind::Command;
        variant.command = Some("printf admitted; sleep 10".into());
        let started = Instant::now();
        with_execution_budget(
            EvalExecutionBudget::new(Duration::from_secs(4)).unwrap(),
            || {
                let output = execute_command_variant(
                    RunContext {
                        suite: &suite,
                        suite_dir: root.path(),
                        output_dir: root.path(),
                        run_id: "run",
                    },
                    &suite.cases[0],
                    &suite.variants[0],
                    1,
                    root.path(),
                    root.path(),
                )?;
                assert_eq!(output.measurements.get("command.timed_out"), Some(&1.0));
                let elapsed = started.elapsed();
                assert!(elapsed >= Duration::from_millis(2500));
                assert!(elapsed < Duration::from_millis(3700));
                assert!(
                    remaining_execution_budget(true)
                        .is_some_and(|remaining| remaining > Duration::ZERO)
                );
                assert_eq!(remaining_execution_budget(false), Some(Duration::ZERO));
                Ok(())
            },
        )
        .unwrap();
    }

    #[test]
    fn execution_budget_restores_after_panic_and_rejects_nesting_without_replacing_outer() {
        let budget = EvalExecutionBudget::new(Duration::from_secs(10)).unwrap();
        let panicked = std::panic::catch_unwind(|| {
            let _: Result<(), EvalError> = with_execution_budget(budget, || {
                let outer = EXECUTION_BUDGET.with(Cell::get);
                assert!(with_execution_budget(budget, || Ok(())).is_err());
                let retained = EXECUTION_BUDGET.with(Cell::get).unwrap();
                assert_eq!(retained.deadline, outer.unwrap().deadline);
                panic!("controlled guard unwind");
            });
        });
        assert!(panicked.is_err());
        assert!(remaining_execution_budget(true).is_none());
        with_execution_budget(budget, || {
            assert!(
                std::thread::spawn(|| remaining_execution_budget(true))
                    .join()
                    .unwrap()
                    .is_none()
            );
            Ok(())
        })
        .unwrap();
        assert!(remaining_execution_budget(true).is_none());
    }

    #[test]
    fn expired_budget_rejects_loaded_suite_before_output_or_workspace_creation() {
        let root = tempfile::tempdir().unwrap();
        let mut suite = minimal_suite("").unwrap();
        for variant in &mut suite.variants {
            variant.executor = EvalExecutorKind::Command;
            variant.command = Some("touch must-not-exist".into());
        }
        let options = EvalRunOptions {
            suite_path: root.path().join("absent-suite.toml"),
            output_root: root.path().join("not-created"),
            run_id: Some("expired".into()),
        };
        let now = Instant::now();
        assert!(
            run_loaded_suite_with_execution_budget(
                &options,
                suite,
                EvalExecutionBudget {
                    execution_deadline: now,
                    deadline: now
                }
            )
            .is_err()
        );
        assert!(!options.output_root.exists());
        assert!(remaining_execution_budget(true).is_none());
    }

    #[test]
    fn loaded_command_suite_obeys_shared_budget_and_retains_expired_execution() {
        let root = tempfile::tempdir().unwrap();
        let suite_path = root.path().join("suite.toml");
        fs::write(
            &suite_path,
            r#"
schema_version = 1
id = "budget-command"
name = "Budget command"
[run]
repetitions = 1
timeout_ms = 10000
isolation = "empty_temp"
randomize_case_order = false
fail_fast = false
[[variants]]
id = "held"
executor = "command"
command = "printf admitted; sleep 10"
[[cases]]
id = "held"
prompt = "bounded command"
[[cases.judges]]
type = "metric_threshold"
metric = "wall_time_ms"
max = 10000
"#,
        )
        .unwrap();
        let suite = load_suite(&suite_path).unwrap();
        let options = EvalRunOptions {
            suite_path,
            output_root: root.path().join("output"),
            run_id: Some("budget".into()),
        };
        let started = Instant::now();
        let result = run_loaded_suite_with_execution_budget(
            &options,
            suite,
            // Include suite/workspace setup in the real deadline while leaving
            // enough time to admit the held command on a loaded test host.
            EvalExecutionBudget::new(Duration::from_secs(2)).unwrap(),
        );
        // Deadline exhaustion degrades evidence without dropping the execution result.
        let result = result.unwrap();
        assert!(!result.variants[0].cases[0].repetitions[0].passed);
        assert!(started.elapsed() < Duration::from_secs(6));
        assert!(remaining_execution_budget(true).is_none());
        let repetition = root
            .path()
            .join("output/budget/cases/held/variants/held/repetitions/0001");
        assert!(repetition.join("command.stdout").exists());
    }

    #[test]
    fn config_toml_overlay_requires_agent_and_isolated_daemon() {
        minimal_suite(
            r#"
[[variants]]
id = "cmd"
executor = "command"
command = "true"
config_toml = "[model]\nprofile = 'x'\n"
"#,
        )
        .expect_err("command variant must reject config_toml");

        let error = minimal_suite(
            r#"
[[variants]]
id = "shared"
executor = "agent"
config_toml = "[model]\nprofile = 'x'\n"
metadata = { daemon_isolation = "shared" }
"#,
        )
        .expect_err("shared daemon must reject config_toml");
        assert!(error.to_string().contains("shared"), "{error}");

        let error = minimal_suite(
            r#"
[[variants]]
id = "bad"
executor = "agent"
config_toml = "not = [valid"
"#,
        )
        .expect_err("invalid TOML overlay");
        assert!(error.to_string().contains("not valid TOML"), "{error}");
    }

    #[test]
    fn follow_up_restart_requires_isolated_daemon() {
        let error = minimal_suite(
            r#"
[[variants]]
id = "shared"
executor = "agent"
metadata = { daemon_isolation = "shared" }

[variants.follow_up]
prompt = "again"
restart_daemon = true
"#,
        )
        .expect_err("shared daemon cannot be restarted");
        assert!(error.to_string().contains("restart_daemon"), "{error}");
    }

    #[test]
    fn comparisons_are_validated() {
        let error = minimal_suite(
            r#"
[[comparisons]]
id = "x"
metric = "m"
variant = "cached"
baseline_variant = "missing"
max_ratio = 0.5
"#,
        )
        .expect_err("unknown baseline variant");
        assert!(error.to_string().contains("unknown variant"), "{error}");

        let error = minimal_suite(
            r#"
[[comparisons]]
id = "x"
metric = "m"
variant = "cached"
baseline_variant = "control"
"#,
        )
        .expect_err("needs exactly one bound");
        assert!(error.to_string().contains("exactly one"), "{error}");

        let error = minimal_suite(
            r#"
[[comparisons]]
id = "x"
metric = "m"
variant = "cached"
baseline_variant = "control"
max_ratio = 0.5
min_ratio = 0.1
"#,
        )
        .expect_err("needs exactly one bound");
        assert!(error.to_string().contains("exactly one"), "{error}");

        minimal_suite(
            r#"
[[comparisons]]
id = "x"
metric = "m"
variant = "cached"
baseline_variant = "control"
max_ratio = 0.5
"#,
        )
        .expect("valid comparison");
    }

    #[test]
    fn metric_threshold_variant_scope_must_reference_known_variants() {
        let error = minimal_suite(
            r#"
[[cases]]
id = "scoped"
prompt = "hi"

[[cases.judges]]
type = "metric_threshold"
metric = "m"
min = 1
variants = ["nope"]
"#,
        )
        .expect_err("unknown judge variant");
        assert!(
            error.to_string().contains("unknown variant nope"),
            "{error}"
        );
    }

    #[test]
    fn report_pricing_requires_valid_rates_and_explicit_cache_prices() {
        let ordinary = serde_json::json!({"input_per_million": 2.0, "output_per_million": 4.0});
        let price = model_pricing_from_value(&ordinary).expect("ordinary rates");
        assert!(price.cached_input.is_none());
        for bad in [-1.0, f64::INFINITY, f64::NAN] {
            let value = serde_json::json!({"input_per_million": bad, "output_per_million": 4.0});
            assert!(model_pricing_from_value(&value).is_none());
        }
        let invalid_cache = serde_json::json!({"input_per_million": 2.0, "output_per_million": 4.0, "cached_input_per_million": -1.0});
        assert!(model_pricing_from_value(&invalid_cache).is_none());
    }

    fn priced_usage() -> EvalMeasurementSet {
        [
            ("input_tokens".into(), 100.0),
            ("cached_input_tokens".into(), 80.0),
            ("output_tokens".into(), 10.0),
            ("cache_write_input_tokens".into(), 0.0),
            ("reasoning_tokens".into(), 0.0),
        ]
        .into()
    }

    #[test]
    fn report_cost_subtracts_cache_reads_and_fails_closed_on_unknown_buckets() {
        let price = ModelPricing {
            input: 2.0,
            cached_input: Some(0.5),
            output: 4.0,
        };
        let usage = priced_usage();
        let cost = report_repetition_cost(&usage, price).expect("complete cost");
        assert!((cost - 0.000_12).abs() < 1e-12);
        assert!(
            report_repetition_cost(
                &usage,
                ModelPricing {
                    cached_input: None,
                    ..price
                }
            )
            .is_none()
        );
        for key in usage.keys() {
            let mut missing = usage.clone();
            missing.remove(key);
            assert!(report_repetition_cost(&missing, price).is_none());
        }
        for (key, value) in [
            ("cached_input_tokens", 101.0),
            ("input_tokens", -1.0),
            ("output_tokens", f64::NAN),
            ("output_tokens", 0.5),
            ("cache_write_input_tokens", 1.0),
            ("reasoning_tokens", 1.0),
        ] {
            let mut invalid = usage.clone();
            invalid.insert(key.into(), value);
            assert!(report_repetition_cost(&invalid, price).is_none());
        }
        let mut zero_cache = usage;
        zero_cache.insert("cached_input_tokens".into(), 0.0);
        assert!(
            report_repetition_cost(
                &zero_cache,
                ModelPricing {
                    cached_input: None,
                    ..price
                }
            )
            .is_some()
        );
    }

    #[test]
    fn report_variant_cost_requires_every_attempt_including_failures() {
        let mut variant = variant_result("priced", "unused", 0.0);
        let repetition = |passed| EvalRepetitionResult {
            case_id: "case".into(),
            variant_id: "priced".into(),
            repetition: 1,
            passed,
            outcome: None,
            exit_code: Some(i32::from(!passed)),
            wall_time_ms: 1,
            timeout: None,
            measurements: priced_usage(),
            judges: vec![],
            diagnostics: vec![],
            artifacts: vec![],
        };
        variant.cases.push(EvalCaseRunResult {
            case_id: "case".into(),
            variant_id: "priced".into(),
            pass_rate: 0.5,
            repetitions: vec![repetition(true), repetition(false)],
        });
        let prices = [(
            "model".into(),
            ModelPricing {
                input: 2.0,
                cached_input: Some(0.5),
                output: 4.0,
            },
        )]
        .into();
        let models = [("priced".into(), "model".into())].into();
        let metrics = VariantReportMetrics::from_variant(&variant, &prices, &models);
        assert!((metrics.estimated_cost.expect("both attempts") - 0.000_24).abs() < 1e-12);
        variant.cases[0].repetitions[1].measurements.clear();
        assert!(
            VariantReportMetrics::from_variant(&variant, &prices, &models)
                .estimated_cost
                .is_none()
        );
        variant.cases.clear();
        assert!(
            VariantReportMetrics::from_variant(&variant, &prices, &models)
                .estimated_cost
                .is_none()
        );
    }

    #[test]
    fn cost_weighted_scoring_is_rejected_instead_of_fabricated() {
        let mut suite = minimal_suite("").expect("suite");
        suite.score.cost = 1.0;
        assert!(
            matches!(validate_suite(&suite), Err(EvalError::Validation(message)) if message.contains("cost-weighted scoring"))
        );
        suite.score.cost = 0.0;
        let aggregated = aggregate_variant(&suite, &suite.variants[0], vec![]);
        assert_eq!(aggregated.score.cost.to_bits(), 0.0_f64.to_bits());
    }

    fn variant_result(id: &str, metric: &str, value: f64) -> EvalVariantRunResult {
        EvalVariantRunResult {
            variant_id: id.to_string(),
            cases: Vec::new(),
            not_run: vec![],
            pass_rate: 1.0,
            measurements: BTreeMap::from([(metric.to_string(), value)]),
            score: bcode_eval_models::EvalScore {
                correctness: 1.0,
                efficiency: 1.0,
                speed: 1.0,
                cost: 1.0,
                stability: 1.0,
                overall: 1.0,
            },
        }
    }

    #[test]
    fn comparisons_evaluate_ratios_and_fail_closed_on_missing_metrics() {
        let suite = minimal_suite(
            r#"
[[comparisons]]
id = "lower"
metric = "m"
variant = "cached"
baseline_variant = "control"
max_ratio = 0.35

[[comparisons]]
id = "higher"
metric = "m"
variant = "control"
baseline_variant = "cached"
min_ratio = 2.0
required = false
"#,
        )
        .expect("suite");
        let variants = vec![
            variant_result("cached", "m", 10.0),
            variant_result("control", "m", 100.0),
        ];
        let results = evaluate_comparisons(&suite, &variants);
        assert_eq!(results.len(), 2);
        assert!(results[0].passed, "{}", results[0].detail);
        assert!((results[0].ratio.unwrap() - 0.1).abs() < 1e-9);
        assert!(results[1].passed);
        assert!(!results[1].required);

        let missing = vec![
            variant_result("cached", "other", 10.0),
            variant_result("control", "m", 100.0),
        ];
        let results = evaluate_comparisons(&suite, &missing);
        assert!(!results[0].passed);
        assert!(results[0].ratio.is_none());
        assert!(results[0].detail.contains("unavailable"));

        let zero_baseline = vec![
            variant_result("cached", "m", 10.0),
            variant_result("control", "m", 0.0),
        ];
        assert!(!evaluate_comparisons(&suite, &zero_baseline)[0].passed);
    }

    #[test]
    fn names_with_quotes_make_a_valid_suite() {
        let root = tempfile::tempdir().unwrap();
        let name = "The \"best\" C:\\suite\nand [more]";
        init_suite(root.path(), "quoted", name).unwrap();
        add_case(root.path(), "second", name, None).unwrap();
        let suite = load_suite(root.path().join("suite.toml")).unwrap();
        assert_eq!(suite.name, name);
        assert_eq!(suite.cases[1].name.as_deref(), Some(name));
    }

    #[test]
    fn an_agent_id_with_a_dot_restricts_that_agent() {
        let root = tempfile::tempdir().unwrap();
        let variant: EvalVariant = serde_json::from_value(serde_json::json!({
            "id": "v", "executor": "agent", "allowed_tools": ["read"],
            "metadata": {"agent_id": "review.strict"}
        }))
        .unwrap();
        let path = write_agent_policy_overlay(
            &variant,
            &root.path().join("repetitions/0001"),
            &["write".to_owned()].into(),
        )
        .unwrap()
        .unwrap();
        let overlay: toml::Value = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let tools = &overlay["agent"]["review.strict"]["tools"];
        assert_eq!(tools["read"].as_bool(), Some(true));
        assert_eq!(tools["write"].as_bool(), Some(false));
    }

    #[test]
    fn a_campaign_is_found_in_the_directory_it_is_loaded_from() {
        let root = tempfile::tempdir().unwrap();
        init_suite(root.path(), "suite", "Suite").unwrap();
        let started = start_improvement_campaign(
            root.path().join("suite.toml"),
            EvalImprovementStartOptions {
                output_root: root.path().join("campaigns"),
                campaign_id: Some("campaign".into()),
                name: None,
                baseline_run: None,
                objective: EvalImprovementObjective::default(),
            },
        )
        .unwrap();
        let moved = root.path().join("moved");
        fs::rename(started.output_dir, &moved).unwrap();
        // Started with a relative output root, as by default, or from another place.
        for recorded in ["target/bcode-evals/improvements/campaign", "/elsewhere"] {
            let path = moved.join("campaign.json");
            let mut campaign: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            campaign["output_dir"] = recorded.into();
            fs::write(&path, campaign.to_string()).unwrap();
            for source in [&moved, &path] {
                let campaign = load_improvement_campaign(source).unwrap();
                assert_eq!(campaign.output_dir, moved);
            }
            assert_eq!(load_improvement_generations(&moved).unwrap().len(), 1);
        }
    }

    fn usage_event(
        sequence: u64,
        request_id: &str,
        ordinal: u32,
        input: u32,
        cached: u32,
        written: Option<u32>,
    ) -> bcode_session_models::SessionEvent {
        bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence,
            session_id: bcode_session_models::SessionId::new(),
            provenance: None,
            kind: bcode_session_models::SessionEventKind::ModelUsage {
                turn_id: "t".into(),
                usage: bcode_session_models::SessionTokenUsage {
                    request_id: Some(request_id.into()),
                    observation_ordinal: ordinal,
                    input_tokens: Some(input),
                    output_tokens: Some(5),
                    cached_input_tokens: Some(cached),
                    cache_write_input_tokens: written,
                    ..bcode_session_models::SessionTokenUsage::default()
                },
            },
        }
    }

    #[test]
    fn capture_allowance_rejects_zero_and_malformed_values() {
        for value in ["0", "-1", "'unbounded'"] {
            assert!(minimal_suite(&format!("[metadata]\ncapture_allowance_ms = {value}")).is_err());
        }
        assert!(minimal_suite("[metadata]\ncapture_allowance_ms = 120000").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn isolated_agent_socket_resolves_symlinked_root() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

        // Keep the real socket below the Unix address-length limit independently of TMPDIR.
        // Strict IPC refuses a socket below a directory that others can write to.
        let scratch = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let target = scratch.path().join("target");
        fs::DirBuilder::new().mode(0o700).create(&target).unwrap();
        let alias = scratch.path().join("alias");
        symlink(&target, &alias).unwrap();
        let variant = Path::new("variant");
        let socket = isolated_agent_socket_path(&alias, variant).unwrap();
        assert_eq!(
            socket.parent().unwrap().parent().unwrap(),
            target.canonicalize().unwrap()
        );
        assert_eq!(
            socket,
            isolated_agent_socket_path(&target, variant).unwrap()
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket.clone());
        let _listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();
        let permissions = fs::metadata(socket.parent().unwrap())
            .unwrap()
            .permissions();
        assert_eq!(permissions.mode() & 0o777, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn isolated_agent_socket_preserves_rejection_of_insecure_parent() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = tempfile::tempdir_in("/tmp").unwrap();
        let socket = isolated_agent_socket_path(scratch.path(), Path::new("variant")).unwrap();
        let parent = socket.parent().unwrap();
        fs::create_dir(parent).unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket.clone());
        assert!(bcode_ipc::LocalIpcListener::bind(&endpoint).is_err());
        assert_eq!(
            fs::metadata(parent).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn isolated_agent_socket_rejects_unresolvable_root_without_fallback() {
        let scratch = tempfile::tempdir().unwrap();
        let missing = scratch.path().join("missing");
        assert!(matches!(
            isolated_agent_socket_path(&missing, Path::new("variant")),
            Err(EvalError::Io(_))
        ));
        assert!(!missing.exists());
    }

    #[test]
    fn isolated_agent_state_overrides_and_restores_explicit_process_selection() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let outer = root.join("outer");
        fs::create_dir_all(&outer).unwrap();
        let locations = bcode_config::resolve_state_location_set(
            &bcode_config::StateConfig::default(),
            &bcode_config::StateLocationSelection {
                root: Some(outer.clone()),
                profile: None,
            },
        )
        .unwrap();
        let _inherited_sessions = super::EnvVarGuard::set_path(
            bcode_config::BCODE_SESSION_STORE_DIR_ENV,
            &outer.join("foreign-sessions"),
        );
        let inherited = std::env::var_os(bcode_config::BCODE_SESSION_STORE_DIR_ENV);
        let _outer = bcode_config::push_process_state_location(locations.primary());
        let mut suite = minimal_suite("").unwrap();
        suite.variants[0].config_toml = None;
        let rep = root.join("cases/task/variants/agent/repetitions/0001");
        let isolated = prepare_agent_daemon_isolation(&suite.variants[0], &rep).unwrap();
        assert_eq!(
            bcode_config::default_state_dir(),
            variant_artifact_dir(&rep)
                .join("daemon-state")
                .canonicalize()
                .unwrap()
        );
        let expected_sessions = variant_artifact_dir(&rep).join("daemon-state/sessions");
        assert_eq!(
            std::env::var_os(bcode_config::BCODE_SESSION_STORE_DIR_ENV),
            Some(expected_sessions.as_os_str().to_owned())
        );
        assert_eq!(
            bcode_config::default_session_store_dir(),
            expected_sessions.canonicalize().unwrap()
        );
        drop(isolated);
        assert_eq!(
            std::env::var_os(bcode_config::BCODE_SESSION_STORE_DIR_ENV),
            inherited
        );
        assert_eq!(
            bcode_config::default_state_dir(),
            outer.canonicalize().unwrap()
        );
    }

    #[test]
    fn multi_session_cache_ratios_are_derived_once_and_request_ids_are_session_scoped() {
        let a = bcode_session_models::SessionId::new();
        let b = bcode_session_models::SessionId::new();
        let mut events = vec![
            usage_event(1, "same", 0, 100, 0, None),
            usage_event(2, "hit", 0, 100, 100, None),
        ];
        for event in &mut events {
            event.session_id = a;
        }
        let mut other = vec![
            usage_event(1, "same", 0, 200, 0, None),
            usage_event(2, "hit", 0, 200, 200, None),
        ];
        for event in &mut other {
            event.session_id = b;
        }
        events.extend(other);
        let measurements = session_telemetry(&events).measurements;
        assert!((measurements["input_tokens"] - 600.0).abs() < f64::EPSILON);
        assert!(
            (measurements[bcode_prompt_cache::measurement::ROUND_COUNT] - 4.0).abs() < f64::EPSILON
        );
        assert!(measurements[bcode_prompt_cache::measurement::HIT_ROUND_RATIO] <= 1.0);
    }

    #[test]
    fn session_telemetry_derives_cache_rounds_from_latest_usage_per_request() {
        let mut events = vec![
            usage_event(1, "r0", 0, 1_000, 0, Some(1_000)),
            // A superseded intermediate snapshot for the same request must not add a round.
            usage_event(2, "r1", 0, 1_200, 0, None),
            usage_event(3, "r1", 1, 1_200, 1_000, Some(200)),
            usage_event(4, "r2", 0, 1_400, 1_200, Some(200)),
            // Duplicate delivery and stale cumulative observations must not add tokens.
            usage_event(4, "r2", 0, 1_400, 1_200, Some(200)),
            usage_event(2, "r1", 0, 1_200, 0, None),
        ];
        let session_id = events[0].session_id;
        for event in &mut events {
            event.session_id = session_id;
        }
        let telemetry = session_telemetry(&events);
        let measurements = &telemetry.measurements;
        assert!((measurements[bcode_prompt_cache::measurement::ROUND_COUNT] - 3.0).abs() < 1e-9);
        assert!(
            (measurements[bcode_prompt_cache::measurement::HIT_ROUND_RATIO] - 1.0).abs() < 1e-9
        );
        assert!(
            (measurements[bcode_prompt_cache::measurement::CACHED_INPUT_TOKENS] - 2_200.0).abs()
                < 1e-9
        );
        assert!(
            (measurements[bcode_prompt_cache::measurement::UNCACHED_INPUT_TOKENS] - 0.0).abs()
                < 1e-9
        );
        assert!((measurements["input_tokens"] - 3_600.0).abs() < 1e-9);
        assert!((measurements["output_tokens"] - 15.0).abs() < 1e-9);
        assert!((measurements["total_tokens"] - 3_615.0).abs() < 1e-9);
        assert!((measurements["cache_write_input_tokens"] - 1_400.0).abs() < 1e-9);
        assert!((measurements["cached_input_tokens"] - 2_200.0).abs() < 1e-9);
    }

    #[test]
    fn token_usage_nobody_reported_is_not_zero() {
        let tokens = [
            "input_tokens",
            "output_tokens",
            "total_tokens",
            "cached_input_tokens",
            "cache_write_input_tokens",
            "reasoning_tokens",
        ];
        let variant: EvalVariant = serde_json::from_value(serde_json::json!({
            "id": "v", "executor": "agent", "metadata": {
                "input_cost_per_million_tokens": 2.0, "output_cost_per_million_tokens": 4.0
            }
        }))
        .unwrap();
        let mut silent = usage_event(1, "silent", 0, 0, 0, None);
        if let bcode_session_models::SessionEventKind::ModelUsage { usage, .. } = &mut silent.kind {
            *usage = bcode_session_models::SessionTokenUsage {
                request_id: Some("silent".into()),
                ..Default::default()
            };
        }
        for events in [vec![], vec![silent.clone()]] {
            let mut measurements = session_telemetry(&events).measurements;
            add_cost_estimates(&variant, &mut measurements);
            assert!(measurements.contains_key("tool_call_count"));
            for name in tokens {
                assert!(!measurements.contains_key(name), "{name}");
            }
            assert!(!measurements.keys().any(|key| key.contains("cost")));
        }

        let mut measurements =
            session_telemetry(&[silent, usage_event(2, "r", 0, 0, 0, None)]).measurements;
        assert!(measurements["input_tokens"].abs() < 1e-9);
        assert!((measurements["total_tokens"] - 5.0).abs() < 1e-9);
        assert!(!measurements.contains_key("cache_write_input_tokens"));
        assert!(!measurements.contains_key("reasoning_tokens"));
        add_cost_estimates(&variant, &mut measurements);
        assert!((measurements["estimated_total_cost"] - 0.000_02).abs() < 1e-12);
    }

    #[test]
    fn telemetry_terminal_usage_cannot_be_reopened_by_later_snapshots() {
        let mut terminal = usage_event(2, "request", 1, 100, 80, None);
        if let bcode_session_models::SessionEventKind::ModelUsage { usage, .. } = &mut terminal.kind
        {
            usage.terminal = true;
        }
        let mut events = [
            usage_event(1, "request", 0, 50, 0, None),
            terminal,
            usage_event(3, "request", 2, 200, 0, None),
        ];
        let session_id = events[0].session_id;
        for event in &mut events {
            event.session_id = session_id;
        }
        let measurements = session_telemetry(&events).measurements;
        assert!((measurements["input_tokens"] - 100.0).abs() < 1e-9);
        assert!((measurements["cached_input_tokens"] - 80.0).abs() < 1e-9);
        assert!((measurements[bcode_prompt_cache::measurement::ROUND_COUNT] - 1.0).abs() < 1e-9);
    }

    #[test]
    fn session_telemetry_deduplicates_canonical_delivery_not_distinct_sessions() {
        let mut event = usage_event(1, "request", 1, 100, 80, None);
        event.kind = bcode_session_models::SessionEventKind::ToolCallRequested {
            tool_call_id: "call".into(),
            producer_plugin_id: None,
            tool_name: "filesystem.read".into(),
            arguments_json: r#"{"path":"fixture.txt"}"#.into(),
            working_directory: None,
        };
        let duplicate = event.clone();
        let mut other = event.clone();
        other.session_id = bcode_session_models::SessionId::new();
        let measurements = session_telemetry(&[event, duplicate, other]).measurements;
        assert!((measurements["tool_call_count"] - 2.0).abs() < 1e-9);
        assert!((measurements["session_event_count"] - 2.0).abs() < 1e-9);
    }

    #[test]
    fn compaction_measurement_counts_canonical_boundaries_once() {
        let mut event = usage_event(1, "request", 1, 100, 80, None);
        event.kind = bcode_session_models::SessionEventKind::ContextCompacted {
            summary: "retained task context".into(),
            compacted_through_sequence: 0,
        };
        let duplicate = event.clone();
        let mut next = event.clone();
        next.sequence = 2;
        let measurements = session_telemetry(&[event, duplicate, next]).measurements;
        assert!((measurements["context_compaction_count"] - 2.0).abs() < 1e-9);
        assert!(session_telemetry(&[]).measurements["context_compaction_count"].abs() < 1e-9);
    }

    #[test]
    fn scoped_metric_threshold_skips_other_variants() {
        let judge = EvalJudgeConfig::MetricThreshold {
            metric: "m".into(),
            min: Some(1.0),
            max: None,
            required: true,
            variants: vec!["cached".into()],
        };
        let temp = std::env::temp_dir();
        let empty = EvalMeasurementSet::new();
        let skipped = run_judge(&judge, &temp, &temp, &temp, "", &empty, "control").expect("judge");
        assert!(skipped.passed);
        assert!(!skipped.required);
        assert!(skipped.score.is_none());

        let applied = run_judge(&judge, &temp, &temp, &temp, "", &empty, "cached").expect("judge");
        assert!(!applied.passed);
        assert!(applied.required);
    }

    #[test]
    fn direct_tool_preparation_uses_versioned_opaque_workspace_context() {
        let workspace = std::env::current_dir().expect("working directory");

        let artifact_root = workspace.join("artifacts");

        let request = direct_tool_preparation_request(
            "call-1",
            "fixture.tool",
            &serde_json::json!({"value": 1}),
            &workspace,
            &artifact_root,
            "eval:fixture",
        )
        .expect("preparation request");

        assert_eq!(request.invocation.invocation_id, "call-1");
        assert_eq!(request.invocation.tool_name, "fixture.tool");
        assert_eq!(request.host_context.len(), 2);
        let context = &request.host_context[0];
        assert_eq!(context.schema, bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA);
        assert_eq!(
            context.schema_version,
            bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION
        );
        assert_eq!(
            context.payload["working_directory"],
            workspace.display().to_string()
        );
        assert_eq!(context.payload["workspace_id"], "eval:fixture");
        let artifact = &request.host_context[1];
        assert_eq!(artifact.schema, bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA);
        assert_eq!(
            artifact.schema_version,
            bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION
        );
        assert_eq!(
            artifact.payload["root"],
            artifact_root.display().to_string()
        );
    }

    #[test]
    fn direct_tool_preparation_rejects_relative_workspace() {
        let error = direct_tool_preparation_request(
            "call-1",
            "fixture.tool",
            &serde_json::Value::Null,
            Path::new("relative"),
            Path::new("relative-artifacts"),
            "eval:fixture",
        )
        .expect_err("relative workspace");

        assert!(matches!(error, EvalError::Validation(message) if message.contains("absolute")));
    }

    #[test]
    fn plugin_service_errors_fail_closed_before_payload_decode() {
        let error =
            decode_plugin_service_payload::<bcode_tool::contract::client::PrepareToolEndpoint>(
                "tool preparation",
                bcode_ipc::PluginServiceResponse {
                    payload: b"not-json".to_vec(),
                    error: Some(bcode_ipc::PluginServiceError {
                        code: "invalid_preparation".to_owned(),
                        message: "owner rejected request".to_owned(),
                    }),
                },
            )
            .expect_err("service error");

        assert!(
            matches!(error, EvalError::Client(message) if message.contains("invalid_preparation"))
        );
    }
}
