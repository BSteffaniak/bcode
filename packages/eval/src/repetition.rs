//! One repetition of a case: prepare the workspace, execute, judge and record the outcome.
//!
//! Whatever goes wrong with a repetition is recorded as its outcome, so the others still run.
//! Only a run directory that cannot be written ends the run.

use std::fs;
use std::path::Path;
use std::time::Instant;

use bcode_eval_models::{
    EvalArtifactRef, EvalCase, EvalDiagnostic, EvalDiagnosticSeverity, EvalJudgeConfig,
    EvalJudgeResult, EvalMeasurementSet, EvalObservation, EvalOutcome, EvalPlannedRepetition,
    EvalRepetitionResult, EvalSuite, EvalVariant,
};
use bcode_plugin_sdk::path::display_from_current_dir;

use super::{
    EvalError, WorkspaceDiff, append_observation, execute_variant, git_diff, prepare_workspace,
    progress, relative_artifact, remaining_execution_budget, run_judge, unix_ms, write_json,
};

/// What every repetition of a run shares.
#[derive(Debug, Clone, Copy)]
pub struct RunContext<'a> {
    pub suite: &'a EvalSuite,
    pub suite_dir: &'a Path,
    pub output_dir: &'a Path,
    pub run_id: &'a str,
}

/// What an executor observed.
#[derive(Debug)]
pub struct ExecutionOutput {
    /// What the execution alone came to, before the judges.
    pub outcome: EvalOutcome,
    pub exit_code: Option<i32>,
    pub measurements: EvalMeasurementSet,
    pub diagnostics: Vec<EvalDiagnostic>,
    pub artifacts: Vec<EvalArtifactRef>,
}

impl ExecutionOutput {
    /// An execution that broke before it could be observed.
    fn not_measured(error: &EvalError) -> Self {
        Self {
            outcome: EvalOutcome::NotMeasured,
            exit_code: Some(1),
            measurements: [("eval.execution_failed".into(), 1.0)].into(),
            diagnostics: vec![error_diagnostic(error.to_string())],
            artifacts: vec![EvalArtifactRef {
                kind: "execution_failure".into(),
                path: "execution-failure.json".into(),
            }],
        }
    }
}

const fn error_diagnostic(message: String) -> EvalDiagnostic {
    EvalDiagnostic {
        severity: EvalDiagnosticSeverity::Error,
        message,
    }
}

/// Whether the caller's execution budget still admits a repetition.
pub fn admits_repetition() -> bool {
    let admitted = remaining_execution_budget(false).is_none_or(|remaining| !remaining.is_zero());
    if !admitted {
        progress("execution budget exhausted; no further repetition admitted");
    }
    admitted
}

/// Run one repetition and persist its result.
///
/// # Errors
///
/// Returns an error only when the repetition's directory or result cannot be written.
pub fn run(
    context: RunContext<'_>,
    case: &EvalCase,
    variant: &EvalVariant,
    repetition: u32,
) -> Result<EvalRepetitionResult, EvalError> {
    let rep_dir = context
        .output_dir
        .join("cases")
        .join(&case.id)
        .join("variants")
        .join(&variant.id)
        .join("repetitions")
        .join(format!("{repetition:04}"));
    fs::create_dir_all(&rep_dir)?;
    progress(format!(
        "starting repetition: variant={} case={} rep={}/{} artifact_dir={}",
        variant.id,
        case.id,
        repetition,
        context.suite.run.repetitions,
        display_from_current_dir(&rep_dir)
    ));
    let result = match evaluate(context, &rep_dir, case, variant, repetition) {
        Ok(result) => result,
        Err(error) => {
            write_execution_failure(&rep_dir, &error)?;
            let execution = ExecutionOutput::not_measured(&error);
            EvalRepetitionResult {
                timeout: Some(context.suite.run.resolved_timeout(case)),
                case_id: case.id.clone(),
                variant_id: variant.id.clone(),
                repetition,
                passed: false,
                outcome: Some(execution.outcome),
                exit_code: execution.exit_code,
                wall_time_ms: 0,
                measurements: execution.measurements,
                judges: Vec::new(),
                diagnostics: execution.diagnostics,
                artifacts: execution.artifacts,
            }
        }
    };
    write_json(rep_dir.join("result.json"), &result)?;
    write_json(rep_dir.join("metrics.json"), &result.measurements)?;
    append_observation(
        &rep_dir,
        &EvalObservation {
            unix_ms: unix_ms(),
            source: "repetition_finished".into(),
            payload: serde_json::to_value(&result)?,
        },
    )?;
    progress(format!(
        "finished repetition: variant={} case={} rep={} outcome={} wall={}ms",
        variant.id,
        case.id,
        repetition,
        result.effective_outcome(),
        result.wall_time_ms
    ));
    Ok(result)
}

fn write_execution_failure(rep_dir: &Path, error: &EvalError) -> Result<(), EvalError> {
    write_json(
        rep_dir.join("execution-failure.json"),
        &serde_json::json!({
            "schema_version": 1,
            "error": error.to_string(),
            "outcome": "execution_failed",
            "capture_complete": false,
        }),
    )
}

fn evaluate(
    context: RunContext<'_>,
    rep_dir: &Path,
    case: &EvalCase,
    variant: &EvalVariant,
    repetition: u32,
) -> Result<EvalRepetitionResult, EvalError> {
    let RunContext {
        suite, suite_dir, ..
    } = context;
    let workspace = prepare_workspace(suite, suite_dir, rep_dir, case).map_err(|error| {
        EvalError::Validation(format!("the workspace could not be prepared: {error}"))
    })?;
    progress(format!(
        "executing: variant={} case={} rep={} executor={:?}",
        variant.id, case.id, repetition, variant.executor
    ));
    let start = Instant::now();
    let execution = match execute_variant(context, case, variant, repetition, rep_dir, &workspace) {
        Ok(output) => output,
        Err(error) => {
            write_execution_failure(rep_dir, &error)?;
            ExecutionOutput::not_measured(&error)
        }
    };
    let wall_time_ms = start.elapsed().as_millis();
    let ExecutionOutput {
        outcome: execution_outcome,
        exit_code,
        mut measurements,
        mut diagnostics,
        mut artifacts,
    } = execution;
    if execution_outcome != EvalOutcome::NotMeasured {
        measurements.insert("wall_time_ms".into(), wall_time_ms as f64);
    }
    let diff = match git_diff(&workspace, rep_dir) {
        Ok(diff) => Some(diff),
        Err(error) => {
            diagnostics.push(EvalDiagnostic {
                severity: EvalDiagnosticSeverity::Warning,
                message: format!("post-execution diff unavailable: {error}"),
            });
            measurements.insert("eval.diff_unavailable".into(), 1.0);
            None
        }
    };
    if let Some(diff) = &diff {
        let diff_path = rep_dir.join("diff.patch");
        fs::write(&diff_path, &diff.text)?;
        measurements.insert("diff_bytes".into(), diff.bytes() as f64);
        let stats = &diff.stats;
        measurements.insert("diff_files_changed".into(), stats.files_changed as f64);
        measurements.insert("diff_additions".into(), stats.additions as f64);
        measurements.insert("diff_deletions".into(), stats.deletions as f64);
        artifacts.push(relative_artifact(context.output_dir, "diff", &diff_path));
        if diff.incomplete {
            diagnostics.push(EvalDiagnostic {
                severity: EvalDiagnosticSeverity::Warning,
                message: "the listing of the workspace leaves out contents; a judge of the diff that depends on them breaks"
                    .into(),
            });
        }
    }

    let mut judges = Vec::new();
    if execution_outcome == EvalOutcome::NotMeasured {
        progress("not judging: the execution was not measured");
    } else if let Some(diff) = &diff {
        let subject = JudgedRepetition {
            suite_dir,
            rep_dir,
            workspace: &workspace,
            diff,
            measurements: &measurements,
            variant_id: &variant.id,
        };
        judges.extend(case.judges.iter().map(|judge| {
            let result = subject.judge(judge);
            progress(format!(
                "judge finished: variant={} case={} rep={} kind={} outcome={} required={}",
                variant.id,
                case.id,
                repetition,
                result.kind,
                result.effective_outcome(),
                result.required
            ));
            result
        }));
    } else if !case.judges.is_empty() {
        diagnostics.push(EvalDiagnostic {
            severity: EvalDiagnosticSeverity::Warning,
            message: "judges unavailable: post-execution diff was not observed".into(),
        });
    }
    for judge in &judges {
        for (key, value) in &judge.measurements {
            measurements.insert(key.clone(), *value);
        }
    }
    let outcome = repetition_outcome(execution_outcome, diff.is_some(), &judges);
    Ok(EvalRepetitionResult {
        timeout: Some(suite.run.resolved_timeout(case)),
        case_id: case.id.clone(),
        variant_id: variant.id.clone(),
        repetition,
        passed: outcome == EvalOutcome::Passed,
        outcome: Some(outcome),
        exit_code,
        wall_time_ms,
        measurements,
        judges,
        diagnostics,
        artifacts,
    })
}

/// The execution's own outcome unless it passed; then what the required judges add up to.
///
/// One requirement that was missed fails the repetition, even when another judge broke.
fn repetition_outcome(
    execution: EvalOutcome,
    diff_observed: bool,
    judges: &[EvalJudgeResult],
) -> EvalOutcome {
    if execution != EvalOutcome::Passed {
        return execution;
    }
    if !diff_observed {
        return EvalOutcome::NotMeasured;
    }
    judges
        .iter()
        .filter(|judge| judge.required)
        .map(|judge| match judge.effective_outcome() {
            // The execution ended in time. A judge command that did not says the result missed
            // the requirement within the judge's limit.
            EvalOutcome::TimedOut => EvalOutcome::Failed,
            outcome => outcome,
        })
        .filter(|outcome| *outcome != EvalOutcome::Passed)
        .min()
        .unwrap_or(EvalOutcome::Passed)
}

/// What the judges of one repetition look at.
struct JudgedRepetition<'a> {
    suite_dir: &'a Path,
    rep_dir: &'a Path,
    workspace: &'a Path,
    diff: &'a WorkspaceDiff,
    measurements: &'a EvalMeasurementSet,
    variant_id: &'a str,
}

impl JudgedRepetition<'_> {
    /// Judge, turning an error of the judge into a result that says so.
    fn judge(&self, judge: &EvalJudgeConfig) -> EvalJudgeResult {
        run_judge(
            judge,
            self.suite_dir,
            self.rep_dir,
            self.workspace,
            self.diff,
            self.measurements,
            self.variant_id,
        )
        .unwrap_or_else(|error| {
            let (kind, required) = judge_identity(judge);
            EvalJudgeResult {
                kind: kind.into(),
                passed: false,
                outcome: Some(EvalOutcome::GraderError),
                required,
                score: None,
                measurements: EvalMeasurementSet::new(),
                diagnostics: vec![error_diagnostic(format!("the {kind} judge broke: {error}"))],
                artifacts: Vec::new(),
            }
        })
    }
}

const fn judge_identity(judge: &EvalJudgeConfig) -> (&'static str, bool) {
    match judge {
        EvalJudgeConfig::ExactDiff { required, .. } => ("exact_diff", *required),
        EvalJudgeConfig::Command { required, .. } => ("command", *required),
        EvalJudgeConfig::FileSnapshot { required, .. } => ("file_snapshot", *required),
        EvalJudgeConfig::Regex { required, .. } => ("regex", *required),
        EvalJudgeConfig::MetricThreshold { required, .. } => ("metric_threshold", *required),
    }
}

/// The first explanation of why a repetition did not pass.
pub fn explanation(repetition: &EvalRepetitionResult) -> Option<&str> {
    let judged = repetition
        .judges
        .iter()
        .filter(|judge| judge.required && !judge.passed)
        .flat_map(|judge| &judge.diagnostics);
    let own = |severity| {
        repetition
            .diagnostics
            .iter()
            .filter(move |diagnostic| diagnostic.severity == severity)
    };
    own(EvalDiagnosticSeverity::Error)
        .chain(judged)
        .chain(own(EvalDiagnosticSeverity::Warning))
        .map(|diagnostic| diagnostic.message.as_str())
        .next()
}

/// The planned repetitions of a variant that are missing from `ran`.
pub fn not_run(
    suite: &EvalSuite,
    ran: &std::collections::BTreeSet<(&str, u32)>,
) -> Vec<EvalPlannedRepetition> {
    suite
        .cases
        .iter()
        .flat_map(|case| (1..=suite.run.repetitions).map(move |repetition| (case, repetition)))
        .filter(|(case, repetition)| !ran.contains(&(case.id.as_str(), *repetition)))
        .map(|(case, repetition)| EvalPlannedRepetition {
            case_id: case.id.clone(),
            repetition,
        })
        .collect()
}
