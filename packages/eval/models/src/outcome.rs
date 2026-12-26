//! What a repetition, a judge, a comparison or a run came to.
//!
//! `passed` alone cannot tell a wrong answer from one that was never graded. These types keep
//! the difference from the result file to the exit code. Only [`EvalOutcome::Passed`] is a pass.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{
    EvalCaseRunResult, EvalComparisonResult, EvalDiagnosticSeverity, EvalJudgeResult,
    EvalRegressionReport, EvalRepetitionResult, EvalRunResult, EvalVariantRunResult,
};

/// What one evaluated thing came to.
///
/// The outcomes after `Passed` are in the order in which they name a group. `Passed` sorts first
/// but names a group only when everything passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalOutcome {
    /// It ran and met every requirement.
    Passed,
    /// It ran and missed a requirement.
    Failed,
    /// It ran into its time limit.
    TimedOut,
    /// It ran, but grading it broke, so nobody knows whether it met the requirements.
    GraderError,
    /// It did not run, or what should have been judged was never observed.
    NotMeasured,
}

impl EvalOutcome {
    /// Human-readable name for tables and messages.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::TimedOut => "timed out",
            Self::GraderError => "grader error",
            Self::NotMeasured => "not measured",
        }
    }

    /// Process exit status of a command that reports this outcome.
    ///
    /// The values other than zero stay clear of the statuses the command line uses for its own
    /// errors (1 to 4), so a caller can tell a failed run from an evaluation that broke.
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Passed => 0,
            Self::Failed => 10,
            Self::TimedOut => 11,
            Self::GraderError => 12,
            Self::NotMeasured => 13,
        }
    }

    /// Whether this is a statement about the evaluated subject: it passed, failed or timed out.
    #[must_use]
    pub const fn is_verdict(self) -> bool {
        matches!(self, Self::Passed | Self::Failed | Self::TimedOut)
    }
}

impl fmt::Display for EvalOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// How many repetitions came to each outcome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalOutcomeCounts {
    /// Repetitions that passed.
    pub passed: u32,
    /// Repetitions that failed.
    pub failed: u32,
    /// Repetitions that ran into their time limit.
    pub timed_out: u32,
    /// Repetitions whose grading broke.
    pub grader_error: u32,
    /// Repetitions without an observation, including planned ones that never ran.
    pub not_measured: u32,
}

impl EvalOutcomeCounts {
    /// Count one more repetition.
    pub const fn add(&mut self, outcome: EvalOutcome) {
        let count = match outcome {
            EvalOutcome::Passed => &mut self.passed,
            EvalOutcome::Failed => &mut self.failed,
            EvalOutcome::TimedOut => &mut self.timed_out,
            EvalOutcome::GraderError => &mut self.grader_error,
            EvalOutcome::NotMeasured => &mut self.not_measured,
        };
        *count = count.saturating_add(1);
    }

    /// Repetitions with a verdict about the subject.
    #[must_use]
    pub const fn verdicts(&self) -> u32 {
        self.passed
            .saturating_add(self.failed)
            .saturating_add(self.timed_out)
    }

    /// Repetitions without a verdict: grader errors and those not measured.
    #[must_use]
    pub const fn without_verdict(&self) -> u32 {
        self.grader_error.saturating_add(self.not_measured)
    }

    /// All counted repetitions.
    #[must_use]
    pub const fn total(&self) -> u32 {
        self.verdicts().saturating_add(self.without_verdict())
    }

    /// Share of passes among the repetitions with a verdict; `None` when there is no verdict.
    #[must_use]
    pub fn verdict_pass_rate(&self) -> Option<f64> {
        (self.verdicts() > 0).then(|| f64::from(self.passed) / f64::from(self.verdicts()))
    }

    /// The outcome of the whole group.
    ///
    /// It passed only when everything passed. Otherwise the first of failed, timed out, grader
    /// error and not measured that occurs names it. An empty group was not measured.
    #[must_use]
    pub const fn outcome(&self) -> EvalOutcome {
        if self.failed > 0 {
            EvalOutcome::Failed
        } else if self.timed_out > 0 {
            EvalOutcome::TimedOut
        } else if self.grader_error > 0 {
            EvalOutcome::GraderError
        } else if self.not_measured > 0 || self.passed == 0 {
            EvalOutcome::NotMeasured
        } else {
            EvalOutcome::Passed
        }
    }
}

impl FromIterator<EvalOutcome> for EvalOutcomeCounts {
    fn from_iter<I: IntoIterator<Item = EvalOutcome>>(outcomes: I) -> Self {
        let mut counts = Self::default();
        for outcome in outcomes {
            counts.add(outcome);
        }
        counts
    }
}

/// Lists the outcomes that occur, such as `2 passed, 1 timed out`.
impl fmt::Display for EvalOutcomeCounts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for (count, outcome) in [
            (self.passed, EvalOutcome::Passed),
            (self.failed, EvalOutcome::Failed),
            (self.timed_out, EvalOutcome::TimedOut),
            (self.grader_error, EvalOutcome::GraderError),
            (self.not_measured, EvalOutcome::NotMeasured),
        ] {
            if count > 0 {
                write!(formatter, "{separator}{count} {outcome}")?;
                separator = ", ";
            }
        }
        if separator.is_empty() {
            formatter.write_str(EvalOutcome::NotMeasured.label())?;
        }
        Ok(())
    }
}

/// A planned repetition that never ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalPlannedRepetition {
    /// Case id.
    pub case_id: String,
    /// One-based repetition index.
    pub repetition: u32,
}

impl EvalJudgeResult {
    /// The recorded outcome, or the one an older result implies.
    #[must_use]
    pub const fn effective_outcome(&self) -> EvalOutcome {
        match self.outcome {
            Some(outcome) => outcome,
            None if self.passed => EvalOutcome::Passed,
            None => EvalOutcome::Failed,
        }
    }
}

impl EvalRepetitionResult {
    /// The recorded outcome, or the one an older result implies.
    ///
    /// Older results recorded a command that ran into its time limit as passed when its judges
    /// passed. Their measurements still tell, so such a result reads as timed out. They also
    /// recorded an agent whose model turn had ended in an error that way, with the error as a
    /// diagnostic, so such a result reads as failed.
    #[must_use]
    pub fn effective_outcome(&self) -> EvalOutcome {
        if let Some(outcome) = self.outcome {
            return outcome;
        }
        let set = |key: &str| self.measurements.get(key).is_some_and(|value| *value > 0.0);
        let ran_an_agent = self.measurements.contains_key("agent_wall_time_ms");
        let missed_a_turn = ran_an_agent
            && self.diagnostics.iter().any(|diagnostic| {
                diagnostic.severity == EvalDiagnosticSeverity::Error
                    && diagnostic.message != OLDER_CLEANUP_ERROR
            });
        if set("eval.execution_failed") {
            EvalOutcome::NotMeasured
        } else if set("command.timed_out")
            || set("workflow.timed_out")
            || (self.exit_code == Some(124) && ran_an_agent)
        {
            EvalOutcome::TimedOut
        } else if self.passed && !missed_a_turn {
            EvalOutcome::Passed
        } else {
            EvalOutcome::Failed
        }
    }
}

/// The only error an older agent result records that says nothing about the agent.
const OLDER_CLEANUP_ERROR: &str = "agent cleanup incomplete; observed execution outcome preserved";

impl EvalCaseRunResult {
    /// Outcomes of the repetitions that ran.
    #[must_use]
    pub fn outcome_counts(&self) -> EvalOutcomeCounts {
        self.repetitions
            .iter()
            .map(EvalRepetitionResult::effective_outcome)
            .collect()
    }
}

impl EvalVariantRunResult {
    /// Outcomes of every planned repetition. One that never ran counts as not measured.
    #[must_use]
    pub fn outcome_counts(&self) -> EvalOutcomeCounts {
        self.cases
            .iter()
            .flat_map(|case| &case.repetitions)
            .map(EvalRepetitionResult::effective_outcome)
            .chain(self.not_run.iter().map(|_| EvalOutcome::NotMeasured))
            .collect()
    }
}

impl EvalComparisonResult {
    /// The recorded outcome, or the one an older result implies.
    #[must_use]
    pub const fn effective_outcome(&self) -> EvalOutcome {
        match self.outcome {
            Some(outcome) => outcome,
            None if self.passed => EvalOutcome::Passed,
            None if self.ratio.is_none() => EvalOutcome::NotMeasured,
            None => EvalOutcome::Failed,
        }
    }
}

impl EvalRunResult {
    /// Outcomes of every planned repetition of every variant.
    #[must_use]
    pub fn outcome_counts(&self) -> EvalOutcomeCounts {
        let mut total = EvalOutcomeCounts::default();
        for counts in self
            .variants
            .iter()
            .map(EvalVariantRunResult::outcome_counts)
        {
            total.passed = total.passed.saturating_add(counts.passed);
            total.failed = total.failed.saturating_add(counts.failed);
            total.timed_out = total.timed_out.saturating_add(counts.timed_out);
            total.grader_error = total.grader_error.saturating_add(counts.grader_error);
            total.not_measured = total.not_measured.saturating_add(counts.not_measured);
        }
        total
    }

    /// The recorded outcome, or the one the repetitions, comparisons and `passed` imply.
    ///
    /// Planned repetitions and required comparisons count alike: the first of failed, timed out,
    /// grader error and not measured that occurs names the run.
    #[must_use]
    pub fn effective_outcome(&self) -> EvalOutcome {
        if let Some(outcome) = self.outcome {
            return outcome;
        }
        let worst = self
            .comparisons
            .iter()
            .filter(|comparison| comparison.required)
            .map(EvalComparisonResult::effective_outcome)
            .chain([self.outcome_counts().outcome()])
            .filter(|outcome| *outcome != EvalOutcome::Passed)
            .min();
        match worst {
            Some(outcome) => outcome,
            None if self.passed => EvalOutcome::Passed,
            None => EvalOutcome::Failed,
        }
    }
}

impl EvalRegressionReport {
    /// The recorded outcome, or the one an older report implies.
    #[must_use]
    pub const fn effective_outcome(&self) -> EvalOutcome {
        match self.outcome {
            Some(outcome) => outcome,
            None if self.regressed => EvalOutcome::Failed,
            None => EvalOutcome::Passed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn older(value: &serde_json::Value) -> EvalRepetitionResult {
        let mut result = json!({
            "case_id": "case", "variant_id": "variant", "repetition": 1,
            "passed": true, "wall_time_ms": 1
        });
        result
            .as_object_mut()
            .unwrap()
            .extend(value.as_object().unwrap().clone());
        serde_json::from_value(result).unwrap()
    }

    #[test]
    fn older_results_load_with_the_outcome_their_measurements_imply() {
        for (fields, expected) in [
            (json!({}), EvalOutcome::Passed),
            (json!({"passed": false}), EvalOutcome::Failed),
            (
                json!({"measurements": {"command.timed_out": 1.0}}),
                EvalOutcome::TimedOut,
            ),
            (
                json!({"measurements": {"command.timed_out": 0.0}}),
                EvalOutcome::Passed,
            ),
            (
                json!({"passed": false, "exit_code": 124, "measurements": {"agent_wall_time_ms": 1.0}}),
                EvalOutcome::TimedOut,
            ),
            (
                json!({"passed": false, "exit_code": 1, "measurements": {"eval.execution_failed": 1.0}}),
                EvalOutcome::NotMeasured,
            ),
            (
                json!({"measurements": {"agent_wall_time_ms": 1.0}, "diagnostics": [
                    {"severity": "error", "message": "model turn finished with outcome Error: x"}
                ]}),
                EvalOutcome::Failed,
            ),
            (
                json!({"measurements": {"agent_wall_time_ms": 1.0}, "diagnostics": [
                    {"severity": "error", "message": OLDER_CLEANUP_ERROR},
                    {"severity": "warning", "message": "slow"}
                ]}),
                EvalOutcome::Passed,
            ),
        ] {
            assert_eq!(older(&fields).effective_outcome(), expected, "{fields}");
        }
    }

    #[test]
    fn a_group_passes_only_when_everything_in_it_passed() {
        use EvalOutcome::{Failed, GraderError, NotMeasured, Passed, TimedOut};
        let outcome = |outcomes: &[EvalOutcome]| {
            outcomes
                .iter()
                .copied()
                .collect::<EvalOutcomeCounts>()
                .outcome()
        };
        assert_eq!(outcome(&[]), NotMeasured);
        assert_eq!(outcome(&[Passed, Passed]), Passed);
        assert_eq!(outcome(&[Passed, NotMeasured]), NotMeasured);
        assert_eq!(outcome(&[NotMeasured, GraderError]), GraderError);
        assert_eq!(outcome(&[GraderError, TimedOut]), TimedOut);
        assert_eq!(outcome(&[TimedOut, Failed, Passed]), Failed);
    }

    #[test]
    fn counts_name_what_occurred_and_keep_unknowns_out_of_the_pass_rate() {
        use EvalOutcome::{GraderError, NotMeasured, Passed, TimedOut};
        let counts = [Passed, TimedOut, GraderError, NotMeasured]
            .into_iter()
            .collect::<EvalOutcomeCounts>();
        assert_eq!(
            counts.to_string(),
            "1 passed, 1 timed out, 1 grader error, 1 not measured"
        );
        assert_eq!(counts.verdict_pass_rate(), Some(0.5));
        assert_eq!(EvalOutcomeCounts::default().verdict_pass_rate(), None);
        assert_eq!(EvalOutcomeCounts::default().to_string(), "not measured");
    }

    #[test]
    fn every_outcome_has_its_own_name_and_exit_code() {
        let outcomes = [
            EvalOutcome::Passed,
            EvalOutcome::Failed,
            EvalOutcome::TimedOut,
            EvalOutcome::GraderError,
            EvalOutcome::NotMeasured,
        ];
        let codes = outcomes
            .iter()
            .map(|outcome| outcome.exit_code())
            .collect::<std::collections::BTreeSet<_>>();
        let names = outcomes
            .iter()
            .map(|outcome| serde_json::to_string(outcome).unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(codes.len(), outcomes.len());
        assert_eq!(names.len(), outcomes.len());
        assert!(
            outcomes
                .iter()
                .all(|outcome| { (outcome.exit_code() == 0) == (*outcome == EvalOutcome::Passed) })
        );
    }
}
