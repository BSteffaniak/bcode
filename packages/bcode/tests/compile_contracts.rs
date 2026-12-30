#![cfg(feature = "testing")]

#[path = "support/cargo_consumer.rs"]
mod cargo_consumer;

use cargo_consumer::{IsolatedConsumer, compiler_errors};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExpectedError {
    code: String,
    required: Vec<String>,
}

#[test]
fn public_sdk_compile_contracts() {
    let consumer = IsolatedConsumer::new("bcode-compile-contract-consumer", "compile-contracts");
    let ui = consumer.package_dir().join("tests/ui");
    let pass_fixtures = discover_rust_fixtures(&ui.join("pass")).expect("pass UI fixtures");
    let fail_fixtures = discover_rust_fixtures(&ui.join("fail")).expect("fail UI fixtures");

    let fail_cases: Vec<(String, PathBuf, Vec<ExpectedError>)> = fail_fixtures
        .into_iter()
        .map(|(name, path)| {
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read compile-fail fixture {name}: {error}"));
            let expected =
                parse_expected_errors(&source, &name).unwrap_or_else(|error| panic!("{error}"));
            (name, path, expected)
        })
        .collect();

    let mut bins = Vec::new();
    for (name, path) in &pass_fixtures {
        bins.push((format!("pass_{name}"), path.clone()));
    }
    for (name, path, _) in &fail_cases {
        bins.push((format!("fail_{name}"), path.clone()));
    }
    consumer.write_manifest(
        &["testing"],
        &[
            ("schemars", &["derive"]),
            ("serde", &["derive"]),
            ("serde_json", &[]),
        ],
        &bins,
    );

    let pass_args: Vec<String> = pass_fixtures
        .iter()
        .flat_map(|(name, _)| ["--bin".to_owned(), format!("pass_{name}")])
        .collect();
    let pass_arg_refs: Vec<&str> = pass_args.iter().map(String::as_str).collect();
    let pass_output = consumer.check(&pass_arg_refs);
    assert!(
        pass_output.status.success(),
        "pass fixtures failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&pass_output.stdout),
        String::from_utf8_lossy(&pass_output.stderr),
    );

    for (name, _, expected) in &fail_cases {
        let bin = format!("fail_{name}");
        let output = consumer.check(&["--bin", &bin]);
        assert!(
            !output.status.success(),
            "compile-fail fixture {name} compiled:\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        let errors = compiler_errors(&output);
        if let Err(message) = verify_compiler_errors(name, &errors, expected) {
            panic!(
                "{message}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

fn discover_rust_fixtures(directory: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let entries = std::fs::read_dir(directory)
        .map_err(|error| format!("read fixture directory {}: {error}", directory.display()))?;
    let mut fixtures = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| format!("read entry in {}: {error}", directory.display()))?
            .path();
        if path.is_file() && path.extension().is_some_and(|extension| extension == "rs") {
            let name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| format!("non-UTF-8 fixture name: {}", path.display()))?
                .to_owned();
            fixtures.push((name, path));
        }
    }
    fixtures.sort_by(|left, right| left.0.cmp(&right.0));
    if fixtures.is_empty() {
        return Err(format!(
            "fixture directory {} contains no .rs fixtures",
            directory.display()
        ));
    }
    Ok(fixtures)
}

fn parse_expected_errors(source: &str, fixture_name: &str) -> Result<Vec<ExpectedError>, String> {
    let mut expected = Vec::new();
    for line in source.lines() {
        let Some(rest) = line.trim_start().strip_prefix("// expect-error:") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(code) = parts.next() else {
            return Err(format!(
                "compile-fail fixture {fixture_name} has an empty `// expect-error:` header"
            ));
        };
        let required: Vec<String> = parts.map(str::to_owned).collect();
        if required.is_empty() {
            return Err(format!(
                "compile-fail fixture {fixture_name} `// expect-error: {code}` must list at least one required diagnostic symbol"
            ));
        }
        expected.push(ExpectedError {
            code: code.to_owned(),
            required,
        });
    }
    if expected.is_empty() {
        return Err(format!(
            "compile-fail fixture {fixture_name} must declare at least one `// expect-error:` header"
        ));
    }
    Ok(expected)
}

fn diagnostic_text(diagnostic: &serde_json::Value) -> String {
    let mut text = String::new();
    collect_diagnostic_messages(diagnostic, &mut text);
    text
}

fn collect_diagnostic_messages(diagnostic: &serde_json::Value, out: &mut String) {
    if let Some(message) = diagnostic["message"].as_str() {
        out.push_str(message);
        out.push('\n');
    }
    if let Some(children) = diagnostic["children"].as_array() {
        for child in children {
            collect_diagnostic_messages(child, out);
        }
    }
}

fn error_matches(error: &serde_json::Value, expected: &ExpectedError) -> bool {
    if error["code"]["code"].as_str() != Some(expected.code.as_str()) {
        return false;
    }
    let text = diagnostic_text(error);
    expected
        .required
        .iter()
        .all(|fragment| text.contains(fragment.as_str()))
}

fn verify_compiler_errors(
    fixture_name: &str,
    errors: &[serde_json::Value],
    expected: &[ExpectedError],
) -> Result<(), String> {
    if errors.is_empty() {
        return Err(format!(
            "compile-fail fixture {fixture_name} produced no compiler errors"
        ));
    }
    let rendered = errors
        .iter()
        .filter_map(|error| error["rendered"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for error in errors {
        if !expected.iter().any(|expect| error_matches(error, expect)) {
            let code = error["code"]["code"].as_str().unwrap_or("<none>");
            let text = diagnostic_text(error);
            return Err(format!(
                "compile-fail fixture {fixture_name} produced an unexpected error [{code}]:\n{text}\nrendered:\n{rendered}"
            ));
        }
    }
    for expect in expected {
        if !errors.iter().any(|error| error_matches(error, expect)) {
            return Err(format!(
                "compile-fail fixture {fixture_name} missed expected error {} {:?}:\n{rendered}",
                expect.code, expect.required
            ));
        }
    }
    Ok(())
}

#[test]
fn discovers_new_fixtures_from_directory_and_rejects_empty() {
    let dir = tempfile::tempdir().unwrap();
    assert!(discover_rust_fixtures(dir.path()).is_err());

    std::fs::write(dir.path().join("beta.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.path().join("alpha.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.path().join("README.txt"), "ignored\n").unwrap();

    let discovered = discover_rust_fixtures(dir.path()).unwrap();
    let names: Vec<&str> = discovered.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta"]);
}

#[test]
fn parses_and_validates_expect_error_headers() {
    let parsed = parse_expected_errors(
        "// comment\n\
         // expect-error: E0277 `InProcessModelProvider` `Rc<()>` `Send`\n\
         // expect-error: E0277 `InProcessModelProvider` `Rc<()>` `Sync`\n\
         fn main() {}\n",
        "sample",
    )
    .unwrap();
    assert_eq!(
        parsed,
        vec![
            ExpectedError {
                code: "E0277".to_owned(),
                required: vec![
                    "`InProcessModelProvider`".to_owned(),
                    "`Rc<()>`".to_owned(),
                    "`Send`".to_owned(),
                ],
            },
            ExpectedError {
                code: "E0277".to_owned(),
                required: vec![
                    "`InProcessModelProvider`".to_owned(),
                    "`Rc<()>`".to_owned(),
                    "`Sync`".to_owned(),
                ],
            },
        ]
    );

    assert!(parse_expected_errors("fn main() {}\n", "missing").is_err());
    assert!(parse_expected_errors("// expect-error:\nfn main() {}\n", "empty").is_err());
    assert!(parse_expected_errors("// expect-error: E0277\nfn main() {}\n", "no_symbols").is_err());
}

#[test]
fn rejects_sync_only_not_send_provider_diagnostic() {
    let expected = parse_expected_errors(
        "// expect-error: E0277 `InProcessModelProvider` `Rc<()>` `Send`\n\
         // expect-error: E0277 `InProcessModelProvider` `Rc<()>` `Sync`\n",
        "provider_must_be_send",
    )
    .unwrap();

    // Even though `NotSendProvider` contains `Send` and `rendered` quotes the
    // trait definition and fixture comment, a `Sync`-only error must not satisfy
    // the separate `` `Send` `` expectation.
    let sync_only = serde_json::json!({
        "code": { "code": "E0277" },
        "message": "`Rc<()>` cannot be shared between threads safely",
        "children": [
            { "message": "within `NotSendProvider`, the trait `Sync` is not implemented for `Rc<()>`" },
            { "message": "required because it appears within the type `NotSendProvider`" },
            { "message": "required by a bound in `InProcessModelProvider`" }
        ],
        "rendered": "// expect-error: E0277 `InProcessModelProvider` `Rc<()>` `Send`\npub trait InProcessModelProvider: Send + Sync + 'static {"
    });
    let send_only = serde_json::json!({
        "code": { "code": "E0277" },
        "message": "`Rc<()>` cannot be sent between threads safely",
        "children": [
            { "message": "within `NotSendProvider`, the trait `Send` is not implemented for `Rc<()>`" },
            { "message": "required because it appears within the type `NotSendProvider`" },
            { "message": "required by a bound in `InProcessModelProvider`" }
        ],
        "rendered": "error[E0277]: `Rc<()>` cannot be sent between threads safely"
    });

    assert!(
        verify_compiler_errors(
            "provider_must_be_send",
            std::slice::from_ref(&sync_only),
            &expected
        )
        .is_err()
    );
    assert!(
        verify_compiler_errors(
            "provider_must_be_send",
            std::slice::from_ref(&send_only),
            &expected
        )
        .is_err()
    );
    assert!(
        verify_compiler_errors(
            "provider_must_be_send",
            &[sync_only.clone(), send_only.clone()],
            &expected
        )
        .is_ok()
    );
    assert!(
        verify_compiler_errors("provider_must_be_send", &[send_only, sync_only], &expected).is_ok()
    );
}

#[test]
fn rejects_unexpected_extra_error_diagnostic() {
    let expected = parse_expected_errors(
        "// expect-error: E0616 `ScriptedProvider` `state`\n",
        "testing_internals_are_private",
    )
    .unwrap();
    let private_field = serde_json::json!({
        "code": { "code": "E0616" },
        "message": "field `state` of struct `ScriptedProvider` is private",
        "children": [],
        "rendered": "error[E0616]: field `state` of struct `ScriptedProvider` is private"
    });
    let unrelated = serde_json::json!({
        "code": { "code": "E0432" },
        "message": "unresolved import `bcode::missing`",
        "children": [],
        "rendered": "error[E0432]: unresolved import `bcode::missing`"
    });

    assert!(
        verify_compiler_errors(
            "testing_internals_are_private",
            std::slice::from_ref(&private_field),
            &expected
        )
        .is_ok()
    );
    assert!(
        verify_compiler_errors(
            "testing_internals_are_private",
            &[private_field, unrelated],
            &expected
        )
        .is_err()
    );
}
