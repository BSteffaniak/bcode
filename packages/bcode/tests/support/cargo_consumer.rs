//! Isolated temporary Cargo consumer for compile-time SDK contract tests.
//!
//! Shared by `compile_contracts.rs` and `compile_feature_gates.rs`; include with
//! `#[path = "support/cargo_consumer.rs"] mod cargo_consumer;`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A temporary standalone Cargo package that path-depends on `bcode`, reuses
/// the workspace lockfile and `[patch.*]` overrides, and runs offline without
/// inheriting workspace members or `bcode`'s dev-dependencies.
pub struct IsolatedConsumer {
    dir: tempfile::TempDir,
    package: PathBuf,
    workspace: PathBuf,
    target_dir: PathBuf,
    name: String,
    patches: String,
}

impl IsolatedConsumer {
    pub fn new(name: &str, target_subdir: &str) -> Self {
        let package = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace = package
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .to_path_buf();
        let dir = tempfile::tempdir().expect("isolated cargo consumer tempdir");
        // Preserve the selected repository dependency revisions and local patches,
        // without copying dev-dependencies that can unify optional features.
        std::fs::copy(workspace.join("Cargo.lock"), dir.path().join("Cargo.lock"))
            .expect("copy workspace Cargo.lock");
        let patches = workspace_patches(&workspace);
        let target_dir = workspace.join("target").join(target_subdir);
        Self {
            dir,
            package,
            workspace,
            target_dir,
            name: name.to_owned(),
            patches,
        }
    }

    pub fn package_dir(&self) -> &Path {
        &self.package
    }

    pub fn write_manifest(
        &self,
        bcode_features: &[&str],
        extra_dependencies: &[(&str, &[&str])],
        bins: &[(String, PathBuf)],
    ) {
        let bcode_path = serde_json::to_string(self.package.to_str().unwrap()).unwrap();
        let features = format_string_list(bcode_features);
        let mut manifest = format!(
            "[package]\nname = {:?}\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             [workspace]\n\
             [dependencies]\n\
             bcode = {{ path = {bcode_path}, default-features = false, features = [{features}] }}\n",
            self.name,
        );
        if !extra_dependencies.is_empty() {
            let workspace_manifest: toml::Value = toml::from_str(
                &std::fs::read_to_string(self.workspace.join("Cargo.toml"))
                    .expect("read workspace Cargo.toml"),
            )
            .expect("parse workspace Cargo.toml");
            let deps = &workspace_manifest["workspace"]["dependencies"];
            for (dep_name, dep_features) in extra_dependencies {
                let version = deps[dep_name]
                    .as_str()
                    .or_else(|| deps[dep_name]["version"].as_str())
                    .unwrap_or_else(|| panic!("workspace dependency {dep_name} has a version"));
                let dep_features = format_string_list(dep_features);
                let _ = writeln!(
                    manifest,
                    "{dep_name} = {{ version = {version:?}, default-features = false, features = [{dep_features}] }}"
                );
            }
        }
        for (bin_name, path) in bins {
            let bin_path = serde_json::to_string(path.to_str().unwrap()).unwrap();
            let _ = write!(
                manifest,
                "\n[[bin]]\nname = {bin_name:?}\npath = {bin_path}\n"
            );
        }
        manifest.push('\n');
        manifest.push_str(&self.patches);
        std::fs::write(self.dir.path().join("Cargo.toml"), manifest)
            .expect("write isolated consumer Cargo.toml");
    }

    pub fn check(&self, extra_args: &[&str]) -> Output {
        Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args([
                "check",
                "--offline",
                "--color=never",
                "--message-format=json",
            ])
            .args(extra_args)
            .arg("--manifest-path")
            .arg(self.dir.path().join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&self.target_dir)
            .current_dir(&self.workspace)
            .output()
            .expect("run isolated cargo check")
    }
}

pub fn compiler_errors(output: &Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-message")
        .map(|message| message["message"].clone())
        .filter(|message| message["level"] == "error")
        .collect()
}

fn format_string_list(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| format!("{value:?}"))
        .collect::<Vec<_>>()
        .join(", ")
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
