//! What a run, its reports and a campaign say when something did not pass.
use super::*;
use bcode_eval_models::EvalOutcome::{Failed, GraderError, NotMeasured, Passed, TimedOut};

const HEADER: &str = r#"
schema_version = 1
id = "honest"
name = "Honest"
[run]
repetitions = 1
timeout_ms = 20000
isolation = "temp_copy"
randomize_case_order = false
fail_fast = false
"#;

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
        }
    }

    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let path = self.root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn run(&self, id: &str, suite: &str) -> EvalRunResult {
        self.run_manifest(id, &format!("{HEADER}{suite}"))
    }

    fn run_manifest(&self, id: &str, manifest: &str) -> EvalRunResult {
        self.write("suite.toml", manifest);
        run_suite(&EvalRunOptions {
            suite_path: self.root.path().join("suite.toml"),
            output_root: self.root.path().join("runs"),
            run_id: Some(id.into()),
        })
        .unwrap()
    }

    fn run_dir(&self, id: &str) -> PathBuf {
        self.root.path().join("runs").join(id)
    }

    /// Record a run whose single case passes or not.
    fn simple_run(&self, id: &str, command: &str) -> PathBuf {
        self.run(id, &command_suite(command, ""));
        self.run_dir(id)
    }
}

/// Every case needs a judge; this one is always content.
const CONTENT: &str =
    "[[cases.judges]]\ntype = \"regex\"\ntarget = \"diff\"\npattern = \"\"\nshould_match = true\n";

fn command_suite(command: &str, judges: &str) -> String {
    let content = if judges.contains("[[cases.judges]]") {
        ""
    } else {
        CONTENT
    };
    format!(
        "[[variants]]\nid = \"v\"\nexecutor = \"command\"\ncommand = {}\n[[cases]]\nid = \"c\"\n{judges}{content}",
        toml_string(command)
    )
}

fn only(run: &EvalRunResult) -> &EvalRepetitionResult {
    &run.variants[0].cases[0].repetitions[0]
}

fn outcomes(run: &EvalRunResult) -> Vec<(String, EvalOutcome)> {
    run.variants
        .iter()
        .flat_map(|variant| &variant.cases)
        .flat_map(|case| &case.repetitions)
        .map(|rep| (rep.case_id.clone(), rep.effective_outcome()))
        .collect()
}

#[test]
fn a_command_over_its_time_limit_does_not_pass_even_when_the_judges_do() {
    let fixture = Fixture::new();
    let run = fixture.run(
        "timeout",
        &command_suite(
            "printf ready; sleep 20",
            "timeout_ms = 200\n[[cases.judges]]\ntype = \"regex\"\ntarget = \"stdout\"\npattern = \"ready\"\nshould_match = true\n",
        ),
    );
    let rep = only(&run);
    assert_eq!(rep.outcome, Some(TimedOut));
    assert!(!rep.passed);
    assert!(rep.judges[0].passed, "the judge itself passed");
    assert_eq!(run.outcome, Some(TimedOut));
    assert!(!run.passed);
    let summary = render_summary_markdown(&run);
    assert!(summary.contains("`c` / `v` / rep 1 — timed out: command deadline exceeded"));
    assert!(render_terminal_summary(&run).contains("winner: none"));
}

#[test]
fn one_bad_case_does_not_end_the_others_and_the_summary_names_it() {
    let fixture = Fixture::new();
    fixture.write("expected.txt", "good\n");
    fixture.write("input/file", "x");
    let snapshot = |expected: &str| {
        format!(
            "[[cases.judges]]\ntype = \"file_snapshot\"\npath = \"out.txt\"\nexpected = \"{expected}\"\n"
        )
    };
    for seed in ["", "[metadata]\npaired_schedule_seed = 7\n"] {
        let suite = format!(
            r#"{seed}
[[variants]]
id = "v"
executor = "command"
command = "true"
[[cases]]
id = "no-fixture"
fixture = "absent"
command = "true"
{CONTENT}[[cases]]
id = "not-delivered"
command = "true"
{}
[[cases]]
id = "no-expectation"
command = "echo good > out.txt"
{}
[[cases]]
id = "good"
command = "echo good > out.txt"
{}"#,
            snapshot("expected.txt"),
            snapshot("absent.txt"),
            snapshot("expected.txt"),
        );
        let run = fixture.run(if seed.is_empty() { "plain" } else { "paired" }, &suite);
        assert_eq!(
            outcomes(&run),
            [
                ("no-fixture".into(), NotMeasured),
                ("not-delivered".into(), Failed),
                ("no-expectation".into(), GraderError),
                ("good".into(), Passed),
            ]
        );
        assert_eq!(run.outcome, Some(Failed));
        let summary = render_summary_markdown(&run);
        for line in [
            "`no-fixture` / `v` / rep 1 — not measured: ",
            "`not-delivered` / `v` / rep 1 — failed: snapshot file out.txt is missing",
            "`no-expectation` / `v` / rep 1 — grader error: ",
            "1 passed, 1 failed, 1 grader error, 1 not measured",
        ] {
            assert!(summary.contains(line), "{line} missing in\n{summary}");
        }
        let problems = summary.split("## Variant Overview").next().unwrap();
        assert!(!problems.contains("`good`"));
    }
}

#[test]
fn a_limit_on_the_wall_time_judges_the_execution() {
    let fixture = Fixture::new();
    let judge = |max: &str| {
        command_suite(
            "sleep 0.2",
            &format!(
                "[[cases.judges]]\ntype = \"metric_threshold\"\nmetric = \"wall_time_ms\"\nmax = {max}\n"
            ),
        )
    };
    let within = fixture.run("within", &judge("15000"));
    assert_eq!(only(&within).outcome, Some(Passed));
    let over = fixture.run("over", &judge("100"));
    assert_eq!(only(&over).outcome, Some(Failed));
    let rep = only(&within);
    assert!((rep.measurements["wall_time_ms"] - rep.wall_time_ms as f64).abs() < f64::EPSILON);
}

#[test]
fn a_required_metric_nobody_recorded_is_not_measured() {
    let run = Fixture::new().run(
        "missing-metric",
        &command_suite(
            "true",
            "[[cases.judges]]\ntype = \"metric_threshold\"\nmetric = \"total_tokens\"\nmax = 5\n",
        ),
    );
    assert_eq!(only(&run).outcome, Some(NotMeasured));
    assert_eq!(only(&run).judges[0].score, None);
    assert_eq!(run.outcome, Some(NotMeasured));
}

#[test]
fn an_optional_judge_that_breaks_is_recorded_but_does_not_decide() {
    let run = Fixture::new().run(
        "optional",
        &command_suite(
            "true",
            "[[cases.judges]]\ntype = \"regex\"\ntarget = \"stdout\"\npattern = \"(\"\nshould_match = true\nrequired = false\n",
        ),
    );
    assert_eq!(only(&run).judges[0].outcome, Some(GraderError));
    assert_eq!(run.outcome, Some(Passed));
}

#[test]
fn commands_learn_the_id_of_their_run() {
    let fixture = Fixture::new();
    fixture.run(
        "run-7",
        &command_suite(
            "printf '%s %s' \"$BCODE_EVAL_RUN_ID\" \"$BCODE_EVAL_SUITE_ID\"",
            "",
        ),
    );
    let stdout = fixture
        .run_dir("run-7")
        .join("cases/c/variants/v/repetitions/0001/stdout.log");
    assert_eq!(fs::read_to_string(stdout).unwrap(), "run-7 honest");
}

#[test]
fn repetitions_skipped_by_fail_fast_are_not_measured() {
    let header = HEADER
        .replace("repetitions = 1", "repetitions = 2")
        .replace("fail_fast = false", "fail_fast = true");
    let run = Fixture::new().run_manifest(
        "fail-fast",
        &format!("{header}[[variants]]\nid = \"v\"\nexecutor = \"command\"\ncommand = \"true\"\n[[cases]]\nid = \"a\"\ncommand = \"false\"\n{CONTENT}[[cases]]\nid = \"b\"\ncommand = \"true\"\n{CONTENT}"),
    );
    assert_eq!(run.variants[0].not_run.len(), 3);
    assert_eq!(run.outcome, Some(Failed));
    let summary = render_summary_markdown(&run);
    assert!(summary.contains("`b` / `v` / rep 1 — not measured: it never ran"));
}

#[test]
fn a_comparison_without_a_baseline_value_is_not_measured() {
    let suite = format!(
        "{}[[variants]]\nid = \"base\"\nexecutor = \"command\"\ncommand = \"true\"\n[[comparisons]]\nid = \"tokens\"\nmetric = \"total_tokens\"\nvariant = \"v\"\nbaseline_variant = \"base\"\nmax_ratio = 1.0\n",
        command_suite("true", "")
    );
    let run = Fixture::new().run("comparison", &suite);
    assert_eq!(run.comparisons[0].outcome, Some(NotMeasured));
    assert!(
        run.comparisons[0]
            .detail
            .contains("no baseline value from base")
    );
    assert_eq!(run.outcome, Some(NotMeasured));
}

#[test]
fn comparing_and_checking_regressions_say_when_there_is_no_baseline() {
    let fixture = Fixture::new();
    let good = fixture.simple_run("good", "true");
    let run = load_run_result(&good).unwrap();
    let report = render_comparison_markdown(&compare_runs(std::slice::from_ref(&run)));
    assert!(report.contains("no baseline"), "{report}");

    let other = fixture.run(
        "other",
        &command_suite("true", "").replace("\"v\"", "\"w\""),
    );
    let report = regressions(
        &run,
        &other,
        &bcode_eval_models::EvalRegressionConfig::default(),
    );
    assert!(!report.regressed);
    assert_eq!(report.outcome, Some(NotMeasured));
    let messages = report
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect::<Vec<_>>();
    assert!(messages.contains(&"variant w has no baseline and was not compared"));
    assert!(messages.contains(&"variant v of the baseline is missing from the candidate"));

    let check = |candidate: &Path| regression_report(good.join("summary.json"), candidate).unwrap();
    let broken = fixture.run(
        "broken",
        &command_suite(
            "true",
            "[[cases.judges]]\ntype = \"exact_diff\"\nexpected_patch = \"absent.patch\"\n",
        ),
    );
    assert_eq!(broken.outcome, Some(GraderError));
    let report = check(&fixture.run_dir("broken"));
    assert!(!report.regressed, "a broken grader is no regression");
    assert_eq!(report.outcome, Some(NotMeasured));
    let report = check(&fixture.simple_run("worse", "false"));
    assert!(report.regressed);
    assert_eq!(report.outcome, Some(Failed));
}

#[test]
fn a_regression_check_that_was_skipped_does_not_pass() {
    let fixture = Fixture::new();
    let run_dir = fixture.simple_run("good", "true");
    let mut run = load_run_result(&run_dir).unwrap();
    run.variants[0].measurements = [("wall_time_ms".into(), 10.0)].into();
    let config = bcode_eval_models::EvalRegressionConfig::default();
    let with = |tokens: Option<f64>| {
        let mut run = run.clone();
        let values = &mut run.variants[0].measurements;
        values.insert("session_event_count".into(), 1.0);
        values.extend(tokens.map(|tokens| ("total_tokens".to_owned(), tokens)));
        run
    };
    for (name, baseline, candidate, expected) in [
        ("a command uses no tokens", run.clone(), run.clone(), Passed),
        ("no increase", with(Some(5.0)), with(Some(5.0)), Passed),
        ("an increase", with(Some(5.0)), with(Some(9.0)), Failed),
        (
            "no candidate value",
            with(Some(5.0)),
            with(None),
            NotMeasured,
        ),
        (
            "no baseline value",
            with(None),
            with(Some(5.0)),
            NotMeasured,
        ),
        ("no value at all", with(None), with(None), NotMeasured),
        (
            "a zero baseline",
            with(Some(0.0)),
            with(Some(5.0)),
            NotMeasured,
        ),
        ("both zero", with(Some(0.0)), with(Some(0.0)), Passed),
    ] {
        let report = regressions(&baseline, &candidate, &config);
        assert_eq!(report.outcome, Some(expected), "{name}: {report:?}");
    }

    let mut added = run.clone();
    let mut variant = added.variants[0].clone();
    variant.variant_id = "new".into();
    added.variants.push(variant);
    let report = regressions(&run, &added, &config);
    assert_eq!(report.outcome, Some(NotMeasured), "a variant of its own");
    let unlimited = bcode_eval_models::EvalRegressionConfig {
        max_token_increase_percent: None,
        ..config
    };
    let report = regressions(&with(None), &with(Some(5.0)), &unlimited);
    assert_eq!(report.outcome, Some(Passed), "no limit, no check");
}

#[test]
fn the_latency_of_an_older_result_is_not_compared() {
    let fixture = Fixture::new();
    let older = fixture.simple_run("older", "true");
    let newer = fixture.simple_run("newer", "true");
    make_older(&older, false);
    let loaded = load_run_result(&older).unwrap();
    for measurements in [
        &loaded.variants[0].measurements,
        &only(&loaded).measurements,
    ] {
        assert!(!measurements.contains_key("wall_time_ms"));
        assert!(measurements.contains_key(JUDGED_WALL_TIME));
    }
    for (baseline, candidate) in [(&older, &newer), (&newer, &older), (&older, &older)] {
        let report = regression_report(baseline.join("summary.json"), candidate).unwrap();
        assert!(!report.regressed);
        assert_eq!(report.outcome, Some(NotMeasured));
        assert!(
            report
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("includes judging")),
            "{report:?}"
        );
    }
}

/// Rewrite a run's summary the way it looked before outcomes were recorded.
fn make_older(run_dir: &Path, false_pass: bool) {
    fn strip(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                fields.remove("outcome");
                fields.remove("not_run");
                fields.values_mut().for_each(strip);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let path = run_dir.join("summary.json");
    let mut summary = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    strip(&mut summary);
    if false_pass {
        summary["passed"] = true.into();
        let variant = &mut summary["variants"][0];
        variant["pass_rate"] = 1.0.into();
        variant["score"]["correctness"] = 1.0.into();
        variant["score"]["overall"] = 0.9.into();
        variant["cases"][0]["pass_rate"] = 1.0.into();
        variant["cases"][0]["repetitions"][0]["passed"] = true.into();
    }
    fs::write(path, summary.to_string()).unwrap();
}

#[test]
fn older_result_files_load_and_lose_a_false_pass() {
    let fixture = Fixture::new();
    for (id, command, expected) in [("ok", "true", Passed), ("no", "false", Failed)] {
        let run_dir = fixture.simple_run(id, command);
        let written = load_run_result(&run_dir).unwrap();
        make_older(&run_dir, false);
        let older = load_run_result(&run_dir).unwrap();
        assert_eq!(older.outcome, Some(expected));
        assert_eq!(older.passed, written.passed);
        assert_eq!(older.variants[0].score, written.variants[0].score);
    }

    fixture.run("late", &command_suite("sleep 20", "timeout_ms = 100\n"));
    let late = fixture.run_dir("late");
    make_older(&late, true);
    let older = load_run_result(&late).unwrap();
    assert_eq!(older.outcome, Some(TimedOut));
    assert!(!older.passed);
    assert!(older.variants[0].pass_rate.abs() < f64::EPSILON);
    assert!(older.variants[0].score.overall.abs() < f64::EPSILON);
    assert!(best_variant(&older).is_none());
}

fn start(fixture: &Fixture, baseline_run: Option<PathBuf>) -> PathBuf {
    start_improvement_campaign(
        fixture.root.path().join("suite.toml"),
        EvalImprovementStartOptions {
            output_root: fixture.root.path().join("campaigns"),
            campaign_id: Some("campaign".into()),
            name: None,
            baseline_run,
            objective: EvalImprovementObjective::default(),
        },
    )
    .unwrap()
    .output_dir
}

fn record(
    campaign: &Path,
    parent: Option<&str>,
    run: Option<PathBuf>,
) -> EvalImprovementGeneration {
    record_improvement_generation(EvalImprovementRecordOptions {
        campaign: campaign.to_path_buf(),
        parent_id: parent.map(Into::into),
        branch: "main".into(),
        delta_kind: EvalImprovementDeltaKind::Baseline,
        summary: "change".into(),
        run,
        patch: None,
        overlays: Vec::new(),
        affected_files: Vec::new(),
        affected_surfaces: Vec::new(),
        expected_impact: None,
        risk: EvalImprovementRisk::Low,
        rationale: None,
    })
    .unwrap()
}

fn decide(
    campaign: &Path,
    id: &str,
    status: EvalImprovementVerdictStatus,
) -> Result<EvalImprovementGeneration, EvalError> {
    decide_improvement_generation(&EvalImprovementDecisionOptions {
        campaign: campaign.to_path_buf(),
        generation_id: id.into(),
        status,
        rationale: "reviewed".into(),
        actor: None,
    })
}

#[test]
fn a_generation_whose_parent_has_no_run_is_neither_improved_nor_promotable() {
    use EvalImprovementVerdictStatus::{Improved, NeedsReview, NoBaseline, Promoted, Rejected};
    let fixture = Fixture::new();
    let good = fixture.simple_run("good", "true");
    let bad = fixture.simple_run("bad", "false");
    let campaign = start(&fixture, None);

    let first = record(&campaign, None, Some(good.clone()));
    assert_eq!(first.verdict.status, NoBaseline);
    assert!(!first.verdict.promotable);
    assert_eq!((&first.vs_parent, &first.vs_baseline), (&None, &None));
    let refused = decide(&campaign, &first.id, Promoted).unwrap_err();
    assert!(refused.to_string().contains("no baseline"), "{refused}");
    let report = fs::read_to_string(campaign.join("reports/campaign.md")).unwrap();
    assert!(report.contains("No baseline: parent 0000-baseline has no run"));

    let empty = record(&campaign, None, None);
    assert_eq!(empty.verdict.status, NeedsReview);
    decide(&campaign, &empty.id, Promoted).unwrap_err();
    decide(&campaign, &empty.id, Rejected).unwrap();

    let failed = record(&campaign, Some(&first.id), Some(bad));
    assert_eq!(
        failed.verdict.status,
        EvalImprovementVerdictStatus::Regressed
    );
    decide(&campaign, &failed.id, Promoted).unwrap_err();

    let fixed = record(&campaign, Some(&failed.id), Some(good));
    assert_eq!(fixed.verdict.status, Improved);
    decide(&campaign, &fixed.id, Promoted).unwrap();
    let campaign = load_improvement_campaign(&campaign).unwrap();
    assert_eq!(campaign.best_generation_id, Some(fixed.id));
}

#[test]
fn a_campaign_does_not_start_from_a_baseline_that_is_no_run() {
    let fixture = Fixture::new();
    fixture.simple_run("good", "true");
    let refused = start_improvement_campaign(
        fixture.root.path().join("suite.toml"),
        EvalImprovementStartOptions {
            output_root: fixture.root.path().join("campaigns"),
            campaign_id: Some("campaign".into()),
            name: None,
            baseline_run: Some(fixture.root.path().join("absent")),
            objective: EvalImprovementObjective::default(),
        },
    );
    assert!(refused.is_err());
    assert!(!fixture.root.path().join("campaigns/campaign").exists());
}

#[test]
fn a_run_that_missed_more_than_its_repetitions_needs_review() {
    let fixture = Fixture::new();
    let bad = fixture.simple_run("bad", "false");
    let suite = format!(
        "{}[[variants]]\nid = \"base\"\nexecutor = \"command\"\ncommand = \"true\"\n[[comparisons]]\nid = \"slower\"\nmetric = \"command_wall_time_ms\"\nvariant = \"v\"\nbaseline_variant = \"base\"\nmax_ratio = 0.5\n",
        command_suite("sleep 0.5", "")
    );
    let run = fixture.run("slower", &suite);
    assert_eq!(run.outcome_counts().outcome(), Passed);
    assert_eq!(run.outcome, Some(Failed));
    let campaign = start(&fixture, Some(bad.clone()));
    let generation = record(&campaign, None, Some(fixture.run_dir("slower")));
    assert_eq!(
        generation.verdict.status,
        EvalImprovementVerdictStatus::NeedsReview
    );
    assert!(!generation.verdict.promotable);
    let rationale = generation.verdict.rationale.unwrap();
    assert!(rationale.contains("required comparison"), "{rationale}");

    // Another gate of the run, such as the paired quality report, leaves only its outcome.
    let before = load_run_result(&bad).unwrap();
    let mut gated = run;
    gated.comparisons.clear();
    let verdict = generation_verdict("parent", Some(&before), Some(&gated));
    assert_eq!(verdict.status, EvalImprovementVerdictStatus::NeedsReview);
}

#[test]
fn a_run_with_repetitions_without_a_verdict_needs_review() {
    let fixture = Fixture::new();
    let bad = fixture.simple_run("bad", "false");
    fixture.run(
        "broken",
        &format!(
            "{}[[cases]]\nid = \"d\"\ncommand = \"true\"\nfixture = \"absent\"\n{CONTENT}",
            command_suite("true", "")
        ),
    );
    let campaign = start(&fixture, Some(bad));
    let generation = record(&campaign, None, Some(fixture.run_dir("broken")));
    assert_eq!(
        generation.verdict.status,
        EvalImprovementVerdictStatus::NeedsReview
    );
    assert!(!generation.verdict.promotable);
}

#[test]
fn artifacts_resolve_below_the_run_whoever_recorded_them() {
    let fixture = Fixture::new();
    let run = fixture.run("artifacts", &command_suite("echo out", ""));
    let rep = only(&run);
    assert!(rep.artifacts.len() >= 3);
    for artifact in &rep.artifacts {
        let path = fixture
            .run_dir("artifacts")
            .join(artifact_path(rep, artifact));
        assert!(path.is_file(), "{}", path.display());
    }
    let nested = EvalArtifactRef {
        kind: "xray_recording".into(),
        path: "xray/manifest.json".into(),
    };
    assert_eq!(
        artifact_path(rep, &nested),
        Path::new("cases/c/variants/v/repetitions/0001/xray/manifest.json")
    );
}

#[test]
fn only_a_completed_model_turn_passes() {
    use bcode_session_models::ModelTurnOutcome;
    for (outcome, expected) in [
        (ModelTurnOutcome::Completed, Passed),
        (ModelTurnOutcome::Error, Failed),
        (ModelTurnOutcome::Cancelled, Failed),
        (ModelTurnOutcome::ToolRoundLimitReached, Failed),
        (ModelTurnOutcome::IdleTimeout, TimedOut),
        (ModelTurnOutcome::ProviderUnavailable, NotMeasured),
    ] {
        assert_eq!(turn_outcome(&outcome), expected);
    }
}

/// Turn the fixture's root into a repository with an uncommitted change.
fn make_dirty_repository(fixture: &Fixture) {
    fixture.write("foreign.txt", "before\n");
    for args in [&["init", "--quiet"][..], &["add", "foreign.txt"][..]] {
        let status = workspace_git(fixture.root.path())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
    fixture.write("foreign.txt", "after\n");
    let diff = workspace_git(fixture.root.path())
        .arg("diff")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&diff.stdout).contains("+after"));
}

fn stored_diff(fixture: &Fixture, id: &str) -> String {
    let repetition = "cases/c/variants/v/repetitions/0001/diff.patch";
    fs::read_to_string(fixture.run_dir(id).join(repetition)).unwrap()
}

#[test]
fn a_run_stores_only_changes_inside_its_workspace() {
    let fixture = Fixture::new();
    make_dirty_repository(&fixture);
    let run = |id: &str, isolation: &str, suite: &str| {
        let manifest = format!("{HEADER}{suite}").replace("temp_copy", isolation);
        fixture.run_manifest(id, &manifest);
        stored_diff(&fixture, id)
    };
    let create = command_suite("echo mine > own.txt", "");
    for isolation in ["empty_temp", "temp_copy", "in_place"] {
        assert_eq!(
            run(&format!("bare-{isolation}"), isolation, &create),
            "--- own.txt\nmine\n",
            "{isolation}"
        );
    }
    let idle = command_suite("true", "");
    assert_eq!(run("idle", "empty_temp", &idle), "");
    // Git skips a damaged repository and would go on to the one around it.
    let damaged = command_suite("mkdir .git && echo mine > own.txt", "");
    assert_eq!(
        run("damaged", "empty_temp", &damaged),
        "--- own.txt\nmine\n"
    );

    fixture.write("case/file.txt", "old\n");
    let status = workspace_git(fixture.root.path())
        .args(["add", "case"])
        .status();
    assert!(status.unwrap().success());
    let change = command_suite("echo new > file.txt", "")
        .replace("id = \"c\"\n", "id = \"c\"\nfixture = \"case\"\n");
    for isolation in ["temp_copy", "in_place"] {
        let diff = run(&format!("fixture-{isolation}"), isolation, &change);
        assert!(diff.contains("-old\n+new\n"), "{isolation}: {diff}");
        assert!(!diff.contains("foreign"), "{isolation}: {diff}");
    }
}

#[test]
fn the_files_of_a_workspace_without_repository_count_as_changed() {
    let fixture = Fixture::new();
    let command = "echo '+ one' > one.txt; mkdir sub; echo two > sub/two.txt";
    let run = fixture.run_manifest(
        "listed",
        &format!("{HEADER}{}", command_suite(command, "")).replace("temp_copy", "empty_temp"),
    );
    assert_eq!(
        stored_diff(&fixture, "listed"),
        "--- one.txt\n+ one\n--- sub/two.txt\ntwo\n"
    );
    let measured = &only(&run).measurements;
    assert_eq!(measured.get("diff_files_changed"), Some(&2.0));
    assert_eq!(measured.get("diff_additions"), Some(&0.0));
    assert_eq!(only(&run).diagnostics, []);

    let command = "head -c 100000 /dev/zero | tr '\\0' x > long.txt";
    let run = fixture.run_manifest(
        "truncated",
        &format!("{HEADER}{}", command_suite(command, "")).replace("temp_copy", "empty_temp"),
    );
    assert!(stored_diff(&fixture, "truncated").contains("[truncated: 65536 of 100000 bytes"));
    let repetition = only(&run);
    assert!(
        repetition.diagnostics[0]
            .message
            .contains("leaves out contents")
    );
    // The judge that every pattern satisfies found its match, and the size is the real one.
    assert_eq!(repetition.effective_outcome(), Passed);
    assert!(repetition.measurements["diff_bytes"] > 100_000.0);
}

#[test]
fn a_judge_of_the_diff_breaks_when_what_it_looks_for_may_be_left_out() {
    let fixture = Fixture::new();
    fixture.write("expected.patch", "--- long.txt\nother\n");
    let regex = |pattern: &str, should_match: bool| {
        format!(
            "[[cases.judges]]\ntype = \"regex\"\ntarget = \"diff\"\npattern = \"{pattern}\"\nshould_match = {should_match}\n"
        )
    };
    let exact = "[[cases.judges]]\ntype = \"exact_diff\"\nexpected_patch = \"expected.patch\"\n";
    let long = "echo shown > long.txt; head -c 100000 /dev/zero | tr '\\0' x >> long.txt; echo forbidden >> long.txt";
    let binary = "printf 'shown\\0forbidden' > file.bin; echo shown > text.txt";
    for (index, (command, judge, expected)) in [
        (long, regex("forbidden", false), GraderError),
        (long, regex("forbidden", true), GraderError),
        (long, regex("shown", false), Failed),
        (long, regex("shown", true), Passed),
        (long, exact.to_owned(), GraderError),
        (binary, regex("forbidden", false), GraderError),
        (binary, regex("shown", true), Passed),
        ("echo fine > a.txt", regex("forbidden", false), Passed),
        ("echo fine > a.txt", exact.to_owned(), Failed),
    ]
    .into_iter()
    .enumerate()
    {
        let manifest = format!("{HEADER}{}", command_suite(command, &judge));
        let id = format!("cut-{index}");
        let run = fixture.run_manifest(&id, &manifest.replace("temp_copy", "empty_temp"));
        assert_eq!(
            only(&run).effective_outcome(),
            expected,
            "{command}: {judge}"
        );
        if expected == GraderError {
            let summary = fs::read_to_string(fixture.run_dir(&id).join("summary.md")).unwrap();
            assert!(summary.contains("leaves out contents"), "{summary}");
        }
    }
}

#[test]
fn commands_do_not_find_a_repository_around_the_output_directory() {
    let fixture = Fixture::new();
    make_dirty_repository(&fixture);
    // Neither in the workspace nor in the directory of the repetition above it.
    let check = "! git rev-parse --git-dir && cd .. && ! git rev-parse --git-dir";
    let judge = format!(
        "[[cases.judges]]\ntype = \"command\"\ncommand = {}\ntimeout_ms = 20000\nexpected_exit_code = 0\n",
        toml_string(check)
    );
    let run = |id: &str, isolation: &str, suite: &str| {
        let manifest = format!("{HEADER}{suite}").replace("temp_copy", isolation);
        let run = fixture.run_manifest(id, &manifest);
        assert_eq!(only(&run).effective_outcome(), Passed, "{id}: {run:?}");
    };
    run("around", "empty_temp", &command_suite(check, &judge));
    // The repository that holds a fixture used in place is the right one.
    fixture.write("case/file.txt", "old\n");
    let suite = command_suite("git rev-parse --git-dir", "")
        .replace("id = \"c\"\n", "id = \"c\"\nfixture = \"case\"\n");
    run("place", "in_place", &suite);
}

#[test]
fn a_copy_of_a_linked_worktree_is_a_repository_of_its_own() {
    let fixture = Fixture::new();
    let git = |args: &[&str]| {
        let output = workspace_git(fixture.root.path())
            .args(["-c", "user.name=a", "-c", "user.email=a@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    fixture.write("file.txt", "old\n");
    git(&["init", "--quiet"]);
    git(&["add", "file.txt"]);
    git(&["commit", "--quiet", "--message", "first"]);
    git(&["worktree", "add", "--quiet", "-b", "linked", "case"]);
    let before = git(&["rev-parse", "linked"]);
    let commit = "echo new > file.txt && git -c user.name=b -c user.email=b@example.invalid commit -qam theirs";
    let suite =
        command_suite(commit, "").replace("id = \"c\"\n", "id = \"c\"\nfixture = \"case\"\n");
    let run = fixture.run("linked", &suite);
    assert_eq!(only(&run).effective_outcome(), Passed, "{run:?}");
    assert_eq!(git(&["rev-parse", "linked"]), before);
    assert!(fixture.root.path().join("case/.git").is_file());
}

/// Runs itself again in a process with the variables that a git hook has.
#[test]
fn commands_do_not_see_the_repository_of_the_caller() {
    const NAME: &str = "outcome_tests::commands_do_not_see_the_repository_of_the_caller";
    if std::env::var_os("GIT_DIR").is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture"])
            .env("GIT_DIR", "/nonexistent/repository")
            .env("GIT_INDEX_FILE", "/nonexistent/index")
            .env("GIT_WORK_TREE", "/nonexistent")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        return;
    }
    let fixture = Fixture::new();
    fixture.write("case/file.txt", "old\n");
    // Git finds the repository of the workspace, and changes to it reach the diff.
    let check = "test -z \"$GIT_DIR$GIT_INDEX_FILE$GIT_WORK_TREE\" && git rev-parse --git-dir";
    let judge = format!(
        "[[cases.judges]]\ntype = \"command\"\ncommand = {}\ntimeout_ms = 20000\nexpected_exit_code = 0\n",
        toml_string(check)
    );
    let suite = command_suite(&format!("{check} && echo new > file.txt"), &judge)
        .replace("id = \"c\"\n", "id = \"c\"\nfixture = \"case\"\n");
    let run = fixture.run("hook", &suite);
    assert_eq!(only(&run).effective_outcome(), Passed, "{run:?}");
    assert!(stored_diff(&fixture, "hook").contains("-old\n+new\n"));

    // A suite can still name a repository itself.
    let own = command_suite("test \"$GIT_DIR\" = mine", "")
        .replace("[[cases]]", "[variants.env]\nGIT_DIR = \"mine\"\n[[cases]]");
    assert_eq!(only(&fixture.run("own", &own)).effective_outcome(), Passed);

    let isolation = prepare_agent_daemon_isolation(
        &load_suite(fixture.root.path().join("suite.toml"))
            .unwrap()
            .variants[0],
        &fixture.root.path().join("agent/repetitions/0001"),
    )
    .unwrap();
    assert!(std::env::var_os("GIT_DIR").is_none());
    assert_eq!(
        std::env::var_os(GIT_CEILING),
        Some(fixture.root.path().join("agent").into_os_string())
    );
    drop(isolation);
    assert!(std::env::var_os("GIT_DIR").is_some());
}

#[test]
fn a_run_id_is_refused_while_its_results_exist() {
    let fixture = Fixture::new();
    let directory = fixture.simple_run("again", "test ! -e left.txt && touch left.txt");
    let summary = fs::read(directory.join("summary.json")).unwrap();
    let options = EvalRunOptions {
        suite_path: fixture.root.path().join("suite.toml"),
        output_root: fixture.root.path().join("runs"),
        run_id: Some("again".into()),
    };
    let error = run_suite(&options).unwrap_err().to_string();
    assert!(error.contains("run already exists"), "{error}");
    assert_eq!(fs::read(directory.join("summary.json")).unwrap(), summary);

    // A directory that somebody prepared but no run has used is fine.
    fs::remove_dir_all(&directory).unwrap();
    fs::create_dir(&directory).unwrap();
    assert!(run_suite(&options).unwrap().passed);
}
