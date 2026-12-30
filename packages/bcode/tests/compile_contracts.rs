#![cfg(feature = "testing")]

#[path = "support/cargo_consumer.rs"]
mod cargo_consumer;

use cargo_consumer::{IsolatedConsumer, compiler_errors};

const PASS_CASES: &[&str] = &["testing_surface", "typed_tool"];

const COMPILE_FAIL_CASES: &[CompileFailCase] = &[
    CompileFailCase {
        name: "provider_must_be_send",
        error_code: "E0277",
        required: &["InProcessModelProvider", "Rc<()>", "Send", "Sync"],
    },
    CompileFailCase {
        name: "tool_handler_must_be_send_sync",
        error_code: "E0277",
        required: &["AgentBuilder::typed_tool", "Rc<()>", "Send", "Sync"],
    },
    CompileFailCase {
        name: "testing_internals_are_private",
        error_code: "E0616",
        required: &["ScriptedProvider", "state"],
    },
];

struct CompileFailCase {
    name: &'static str,
    error_code: &'static str,
    required: &'static [&'static str],
}

#[test]
fn public_sdk_compile_contracts() {
    let consumer = IsolatedConsumer::new("bcode-compile-contract-consumer", "compile-contracts");
    let ui = consumer.package_dir().join("tests/ui");
    let mut bins = Vec::new();
    for &name in PASS_CASES {
        bins.push((
            format!("pass_{name}"),
            ui.join("pass").join(format!("{name}.rs")),
        ));
    }
    for case in COMPILE_FAIL_CASES {
        bins.push((
            format!("fail_{}", case.name),
            ui.join("fail").join(format!("{}.rs", case.name)),
        ));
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

    let pass_args: Vec<String> = PASS_CASES
        .iter()
        .flat_map(|name| ["--bin".to_owned(), format!("pass_{name}")])
        .collect();
    let pass_arg_refs: Vec<&str> = pass_args.iter().map(String::as_str).collect();
    let pass_output = consumer.check(&pass_arg_refs);
    assert!(
        pass_output.status.success(),
        "pass fixtures failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&pass_output.stdout),
        String::from_utf8_lossy(&pass_output.stderr),
    );

    for case in COMPILE_FAIL_CASES {
        let bin = format!("fail_{}", case.name);
        let output = consumer.check(&["--bin", &bin]);
        assert!(
            !output.status.success(),
            "compile-fail fixture {} compiled:\n{}",
            case.name,
            String::from_utf8_lossy(&output.stderr),
        );
        let errors = compiler_errors(&output);
        assert!(
            !errors.is_empty(),
            "compile-fail fixture {} produced no compiler errors:\n{}",
            case.name,
            String::from_utf8_lossy(&output.stderr),
        );
        let rendered = errors
            .iter()
            .filter_map(|error| error["rendered"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for error in &errors {
            let code = error["code"]["code"].as_str();
            assert_eq!(
                code,
                Some(case.error_code),
                "compile-fail fixture {} produced an unexpected error:\n{rendered}",
                case.name,
            );
        }
        for required in case.required {
            assert!(
                rendered.contains(required),
                "compile-fail fixture {} output did not mention {required:?}:\n{rendered}",
                case.name,
            );
        }
    }
}
