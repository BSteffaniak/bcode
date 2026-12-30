#![cfg(feature = "testing")]

use std::path::Path;
use std::process::Output;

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
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package.parent().unwrap().parent().unwrap();
    let consumer = tempfile::tempdir().expect("isolated compile contract consumer");
    let root = consumer.path();
    let fixtures = root.join("src/bin");
    std::fs::create_dir_all(&fixtures).unwrap();
    for directory in ["pass", "fail"] {
        copy_rust_fixtures(&package.join("tests/ui").join(directory), &fixtures);
    }
    std::fs::copy(workspace.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
    let patches = workspace_patches(workspace);
    write_consumer_manifest(root, package, workspace, &patches);

    for &name in PASS_CASES {
        let output = run_cargo(root, workspace, &["run", "--quiet", "--bin", name]);
        assert!(
            output.status.success(),
            "pass fixture {name} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    for case in COMPILE_FAIL_CASES {
        let output = run_cargo(
            root,
            workspace,
            &["check", "--message-format=json", "--bin", case.name],
        );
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

fn copy_rust_fixtures(source: &Path, destination: &Path) {
    for entry in std::fs::read_dir(source).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "rs") {
            let name = path.file_name().unwrap();
            std::fs::copy(&path, destination.join(name)).unwrap();
        }
    }
}

fn run_cargo(root: &Path, workspace: &Path, args: &[&str]) -> Output {
    std::process::Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(args)
        .args(["--offline", "--color=never", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(workspace.join("target/compile-contracts"))
        .current_dir(workspace)
        .output()
        .expect("run isolated Cargo compile contract")
}

fn workspace_patches(workspace: &Path) -> String {
    let manifest = std::fs::read_to_string(workspace.join("Cargo.toml")).unwrap();
    let mut copying = false;
    let mut patches = String::new();
    for line in manifest.lines() {
        if line.trim_start().starts_with('[') {
            copying = line.trim_start().starts_with("[patch.");
        }
        if copying {
            patches.push_str(line);
            patches.push('\n');
        }
    }
    patches
}

fn write_consumer_manifest(root: &Path, package: &Path, workspace: &Path, patches: &str) {
    let schemars = workspace_dependency(workspace, "schemars", Some("derive"));
    let serde = workspace_dependency(workspace, "serde", Some("derive"));
    let serde_json = workspace_dependency(workspace, "serde_json", None);
    let path = serde_json::to_string(package.to_str().unwrap()).unwrap();
    let manifest = format!(
        "[package]\nname = \"bcode-compile-contract-consumer\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
         [workspace]\n\
         [dependencies]\n\
         bcode = {{ path = {path}, default-features = false, features = [\"testing\"] }}\n\
         {schemars}\n\
         {serde}\n\
         {serde_json}\n\
         {patches}",
    );
    std::fs::write(root.join("Cargo.toml"), manifest).unwrap();
}

fn workspace_dependency(workspace: &Path, name: &str, extra_feature: Option<&str>) -> String {
    let manifest: toml::Value =
        toml::from_str(&std::fs::read_to_string(workspace.join("Cargo.toml")).unwrap()).unwrap();
    let dependency = &manifest["workspace"]["dependencies"][name];
    let version = dependency["version"]
        .as_str()
        .expect("workspace dependency has a version");
    let default_features = dependency
        .get("default-features")
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    let mut features = dependency
        .get("features")
        .and_then(toml::Value::as_array)
        .map(|features| {
            features
                .iter()
                .map(|feature| feature.as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Some(extra_feature) = extra_feature
        && !features.iter().any(|feature| feature == extra_feature)
    {
        features.push(extra_feature.to_owned());
    }
    let features = features
        .iter()
        .map(|feature| format!("{feature:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{name} = {{ version = {version:?}, default-features = {default_features}, features = [{features}] }}"
    )
}

fn compiler_errors(output: &Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-message")
        .map(|message| message["message"].clone())
        .filter(|message| message["level"] == "error")
        .collect()
}
