#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Compare scripted text search with the navigation tools, or try the tools after edits.
//!
//! `measure questions|edits <settings as JSON> [question IDs]`, from the repository root. Prints
//! JSON lines.
//!
//! `measure healthy <settings as JSON>` counts problems reported in files that compile.
//! `measure untrusted` shows which code of a project a server runs, and `measure sharing` how several
//! callers and projects share servers. Both make small projects in a temporary directory.
//! `edits` writes to `packages/path-display/src` and puts everything back.

use bcode_code_navigation_plugin::{Navigator, Question, Settings, Tool};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const MEASURE: &str = "plugins/code-navigation-plugin/measure";

#[derive(Deserialize)]
struct Asked {
    id: String,
    /// Arguments of the `rg` calls of a text search. The last one gives the answer.
    text: Vec<Vec<String>>,
    /// The `rg` calls that find the symbol for navigation.
    #[serde(default)]
    find: Vec<Vec<String>>,
    tool: String,
    path: PathBuf,
    /// The whole line the symbol stands on; the first one like it counts.
    at: String,
    symbol: String,
    max_results: Option<usize>,
    /// Right answers. Those that are missing here come from `expected-rust.json`.
    expected: Option<BTreeSet<String>>,
}

type Failure = Box<dyn std::error::Error>;

#[tokio::main]
async fn main() -> Result<(), Failure> {
    let mut arguments = std::env::args().skip(1);
    let mode = arguments
        .next()
        .ok_or("say questions, edits, healthy, untrusted or sharing")?;
    let settings: Settings =
        serde_json::from_str(&arguments.next().unwrap_or_else(|| "{}".into()))?;
    let only: Vec<String> = arguments.collect();
    let root = std::env::current_dir()?.canonicalize()?;
    let navigator = Navigator::default();
    let outcome = match mode.as_str() {
        "questions" => questions(&navigator, &root, &settings, &only).await,
        "edits" => edits(&navigator, &root, &settings).await,
        "healthy" => healthy(&navigator, &root, &settings).await,
        "untrusted" => untrusted().await,
        "sharing" => sharing().await,
        other => Err(format!("unknown mode {other}").into()),
    };
    navigator.stop();
    outcome
}

fn search(root: &Path, steps: &[Vec<String>]) -> Result<(String, usize, Duration), Failure> {
    let start = Instant::now();
    let (mut last, mut bytes) = (String::new(), 0);
    for step in steps {
        let output = Command::new("rg")
            .args(["--no-heading", "--with-filename", "--sort", "path"])
            .args(["--glob", "!plugins/code-navigation-plugin/**"])
            .args(step)
            .current_dir(root)
            .stdin(std::process::Stdio::null())
            .output()?;
        last = String::from_utf8_lossy(&output.stdout).into_owned();
        bytes += last.len();
    }
    Ok((last, bytes, start.elapsed()))
}

/// `path:line` of every match `rg` printed.
fn matches(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .filter_map(|row| {
            let mut parts = row.splitn(3, ':');
            let (path, line) = (parts.next()?, parts.next()?);
            line.parse::<usize>().ok()?;
            Some(format!("{path}:{line}"))
        })
        .collect()
}

/// `path:line` of every result in the text of a navigation answer.
fn listed(tool: Tool, project: &str, text: &str) -> BTreeSet<String> {
    let place = |path: &str, line: &str| {
        if path.starts_with('/') || project.is_empty() {
            format!("{path}:{line}")
        } else {
            format!("{project}/{path}:{line}")
        }
    };
    let mut found = BTreeSet::new();
    let mut file = "";
    for row in text.lines().skip(usize::from(tool == Tool::References)) {
        if row.starts_with("Not listed") || row.starts_with('(') {
            break;
        }
        let number = |text: &str| text.parse::<usize>().is_ok();
        match row.strip_prefix("  ") {
            None if tool == Tool::Definition => {
                if let Some((path, line)) = row.rsplit_once(':').filter(|(_, line)| number(line)) {
                    found.insert(place(path, line));
                }
            }
            None => file = row,
            Some(use_) if tool == Tool::References => {
                if let Some((line, _)) = use_.split_once(':').filter(|(line, _)| number(line)) {
                    found.insert(place(file, line));
                }
            }
            Some(_) => {}
        }
    }
    found
}

fn score(mut found: BTreeSet<String>, expected: &BTreeSet<String>) -> Value {
    // This experiment is itself part of the repository that is asked about.
    found.retain(|place| !place.starts_with("plugins/code-navigation-plugin/"));
    let missed: Vec<_> = expected.difference(&found).take(4).collect();
    let wrong: Vec<_> = found.difference(expected).take(4).collect();
    json!({
        "right": found.intersection(expected).count(),
        "wrong": found.difference(expected).count(),
        "missed": expected.difference(&found).count(),
        "for_example": {"missed": missed, "wrong": wrong},
    })
}

fn line_of(file: &Path, at: &str) -> Result<usize, Failure> {
    let text = std::fs::read_to_string(file)?;
    let index = text.lines().position(|row| row == at);
    Ok(index.ok_or_else(|| format!("{}: no line {at}", file.display()))? + 1)
}

fn milliseconds(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 10_000.0).round() / 10.0
}

async fn questions(
    navigator: &Navigator,
    root: &Path,
    settings: &Settings,
    only: &[String],
) -> Result<(), Failure> {
    let read = |name: &str| std::fs::read_to_string(root.join(MEASURE).join(name));
    let asked: Vec<Asked> = serde_json::from_str(&read("questions.json")?)?;
    let from_rustc: Value = serde_json::from_str(&read("expected-rust.json")?)?;
    for asked in asked {
        if !only.is_empty() && !only.contains(&asked.id) {
            continue;
        }
        let expected = match asked.expected {
            Some(expected) => expected,
            None => serde_json::from_value(from_rustc[&asked.id].clone())?,
        };
        let (output, bytes, time) = search(root, &asked.text)?;
        let text = json!({
            "calls": asked.text.len(), "bytes": bytes, "ms": milliseconds(time),
            "score": score(matches(&output), &expected),
        });
        let (_, find_bytes, find_time) = search(root, &asked.find)?;
        let tool = Tool::named(&format!("code_navigation.{}", asked.tool)).ok_or("tool")?;
        let question = Question {
            line: Some(line_of(&root.join(&asked.path), &asked.at)?),
            path: asked.path,
            symbol: Some(asked.symbol),
            max_results: asked.max_results,
        };
        let target = Navigator::target(root, &question)?;
        let cold = !navigator.is_running(&target);
        let start = Instant::now();
        let answer = navigator
            .ask(tool, &target, &question, settings, true)
            .await;
        let first = start.elapsed();
        let start = Instant::now();
        let _ = navigator
            .ask(tool, &target, &question, settings, true)
            .await;
        let again = start.elapsed();
        let project = target.project.strip_prefix(root)?.display().to_string();
        let note = if answer.complete { "" } else { &answer.text };
        println!(
            "{}",
            json!({
                "id": asked.id, "expected": expected.len(), "text": text,
                "navigation": {
                    "calls": asked.find.len() + 1, "bytes": find_bytes + answer.text.len(),
                    "ms": milliseconds(find_time + first), "again_ms": milliseconds(again),
                    "started_server": cold, "note": note,
                    "mib": navigator.memory(&target).map(|bytes| bytes / 1024 / 1024),
                    "score": score(listed(tool, &project, &answer.text), &expected),
                },
            })
        );
    }
    Ok(())
}

/// Puts a file back when it goes out of scope, also after an error.
struct Restored {
    path: PathBuf,
    text: Option<String>,
}

impl Restored {
    fn new(path: PathBuf) -> Self {
        let text = std::fs::read_to_string(&path).ok();
        Self { path, text }
    }

    fn append(&self, more: &str) -> std::io::Result<()> {
        let text = self.text.as_deref().unwrap_or_default();
        std::fs::write(&self.path, format!("{text}{more}"))
    }
}

impl Drop for Restored {
    fn drop(&mut self) {
        let _ = match &self.text {
            Some(text) => std::fs::write(&self.path, text),
            None => std::fs::remove_file(&self.path),
        };
    }
}

/// Mistakes appended to a file, by the kind of compiler pass that finds them.
const MISTAKES: [(&str, &str); 8] = [
    ("syntax", "\nfn broken( {}\n"),
    ("unknown name", "\nfn broken() { missing(); }\n"),
    ("unknown method", "\nfn broken(p: &Path) { p.missing(); }\n"),
    ("wrong type", "\nfn broken() -> u32 { \"text\" }\n"),
    (
        "missing argument",
        "\nfn broken() { let _ = normalize(); }\n",
    ),
    (
        "missing trait",
        "\nfn broken(p: DisplayPath) { let _ = p < p; }\n",
    ),
    ("borrow", "\nfn broken(p: PathBuf) { drop(p); drop(p); }\n"),
    ("unused variable", "\npub fn broken() { let unused = 1; }\n"),
];

async fn edits(navigator: &Navigator, root: &Path, settings: &Settings) -> Result<(), Failure> {
    let path = PathBuf::from("packages/path-display/src/lib.rs");
    let file = root.join(&path);
    let at = "fn normalize(path: &Path) -> PathBuf {";
    let question = Question {
        line: Some(line_of(&file, at)?),
        path,
        symbol: Some("normalize".into()),
        max_results: None,
    };
    let target = Navigator::target(root, &question)?;
    let ask = async |tool| {
        let start = Instant::now();
        let answer = navigator
            .ask(tool, &target, &question, settings, true)
            .await;
        (answer.text, milliseconds(start.elapsed()))
    };
    let (text, ms) = ask(Tool::References).await;
    println!(
        "{}",
        json!({"step": "start", "ms": ms, "answer": text.lines().next()})
    );
    for round in 1..=10 {
        let mark = format!("fn round_{round}() {{ let _ = normalize(Path::new(\"\")); }}");
        let restored = Restored::new(file.clone());
        restored.append(&format!("\n{mark}\n"))?;
        let (added, added_ms) = ask(Tool::References).await;
        drop(restored);
        let (removed, removed_ms) = ask(Tool::References).await;
        println!(
            "{}",
            json!({
                "step": "edit", "round": round, "ms": [added_ms, removed_ms],
                "fresh": added.contains(&mark) && !removed.contains(&mark),
            })
        );
    }
    {
        let extra = Restored::new(file.with_file_name("extra.rs"));
        let library = Restored::new(file.clone());
        extra
            .append("use crate::normalize;\nfn extra() { let _ = normalize(\"\".as_ref()); }\n")?;
        library.append("\nmod extra;\n")?;
        let (text, ms) = ask(Tool::References).await;
        println!(
            "{}",
            json!({"step": "new file", "ms": ms, "fresh": text.contains("extra.rs")})
        );
    }
    let (text, ms) = ask(Tool::References).await;
    println!(
        "{}",
        json!({"step": "file removed", "ms": ms, "fresh": !text.contains("extra.rs")})
    );
    for (kind, mistake) in MISTAKES {
        let restored = Restored::new(file.clone());
        restored.append(mistake)?;
        let (text, ms) = ask(Tool::Diagnostics).await;
        let start = Instant::now();
        let cargo = Command::new("cargo")
            .args(["check", "--quiet", "--package", "bcode_path_display"])
            .args(["--message-format", "short"])
            .current_dir(root)
            .output()?;
        let compiler = String::from_utf8_lossy(&cargo.stderr).into_owned();
        let compiler: Vec<_> = compiler
            .lines()
            .filter(|row| row.contains("lib.rs:"))
            .collect();
        println!(
            "{}",
            json!({
                "step": "mistake", "kind": kind, "ms": ms, "server": text.lines().skip(1).collect::<Vec<_>>(),
                "cargo_ms": milliseconds(start.elapsed()), "cargo": compiler,
            })
        );
    }
    println!(
        "{}",
        json!({"step": "end", "mib": navigator.memory(&target).map(|bytes| bytes / 1024 / 1024)})
    );
    Ok(())
}

/// Files that the compiler finds nothing wrong with.
const HEALTHY: [&str; 14] = [
    "packages/agent-profile/src/lib.rs",
    "packages/client/src/harness.rs",
    "packages/config/src/permissions.rs",
    "packages/path-display/src/lib.rs",
    "packages/plugin-sdk/src/tool_service.rs",
    "packages/server/src/permission_mode.rs",
    "packages/tool/src/lib.rs",
    "plugins/document-plugin/src/lib.rs",
    "plugins/git-plugin/src/lib.rs",
    "plugins/ocr-plugin/src/lib.rs",
    "packages/xray/web/src/App.tsx",
    "packages/xray/web/src/api.ts",
    "packages/xray/web/src/core/client.ts",
    "packages/xray/web/src/core/store.ts",
];

async fn healthy(navigator: &Navigator, root: &Path, settings: &Settings) -> Result<(), Failure> {
    for path in HEALTHY {
        let question = Question {
            path: path.into(),
            ..Question::default()
        };
        let target = Navigator::target(root, &question)?;
        let start = Instant::now();
        let answer = navigator
            .ask(Tool::Diagnostics, &target, &question, settings, true)
            .await;
        let time = milliseconds(start.elapsed());
        let problems: Vec<_> = answer.text.lines().skip(1).collect();
        println!(
            "{}",
            json!({
                "path": path, "ms": time, "problems": problems.len(), "bytes": answer.text.len(),
                "for_example": problems.iter().take(2).collect::<Vec<_>>(),
                "mib": navigator.memory(&target).map(|bytes| bytes / 1024 / 1024),
            })
        );
    }
    Ok(())
}

/// Make a small package whose build script, procedural macro and compiler wrapper each leave a
/// file named `ran-…` when they run.
fn small_project(root: &Path) -> Result<(), Failure> {
    let marker = |name: &str| format!("\"{}/ran-{name}\"", root.display());
    let package = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")
    };
    let wrapper = root.join("wrapper.sh");
    let files = [
        (
            "Cargo.toml",
            format!(
                "{}[dependencies]\nmacros = {{ path = \"macros\" }}\n[workspace]\nmembers = [\"macros\"]\n",
                package("small")
            ),
        ),
        (
            "src/lib.rs",
            "macros::generate!();\npub fn target() {}\npub fn caller() { target() }\n".into(),
        ),
        (
            "build.rs",
            format!(
                "fn main() {{ std::fs::write({}, \"\").unwrap(); }}\n",
                marker("build-script")
            ),
        ),
        (
            "macros/Cargo.toml",
            format!("{}[lib]\nproc-macro = true\n", package("macros")),
        ),
        (
            "macros/src/lib.rs",
            format!(
                "use proc_macro::TokenStream;\n#[proc_macro]\npub fn generate(_: TokenStream) -> \
                 TokenStream {{\n    let _ = std::fs::write({}, \"\");\n    \
                 \"fn generated() {{ target() }}\".parse().unwrap()\n}}\n",
                marker("procedural-macro")
            ),
        ),
        (
            "wrapper.sh",
            format!(
                "#!/bin/sh\ntouch {}\nexec \"$@\"\n",
                marker("compiler-wrapper")
            ),
        ),
        (
            ".cargo/config.toml",
            format!("[build]\nrustc-wrapper = \"{}\"\n", wrapper.display()),
        ),
    ];
    for (name, text) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
        std::fs::write(path, text)?;
    }
    let executable = Command::new("chmod").arg("+x").arg(&wrapper).status()?;
    executable
        .success()
        .then_some(())
        .ok_or_else(|| "chmod failed".into())
}

fn small_question() -> Question {
    Question {
        path: "src/lib.rs".into(),
        line: Some(2),
        symbol: Some("target".into()),
        max_results: None,
    }
}

async fn untrusted() -> Result<(), Failure> {
    for run_project_code in [false, true] {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        small_project(&root)?;
        let settings = Settings {
            run_project_code,
            wait_seconds: 50,
            ..Settings::default()
        };
        let navigator = Navigator::default();
        let target = Navigator::target(&root, &small_question())?;
        let start = Instant::now();
        let answer = navigator
            .ask(
                Tool::References,
                &target,
                &small_question(),
                &settings,
                true,
            )
            .await;
        let time = milliseconds(start.elapsed());
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut ran = Vec::new();
        for entry in std::fs::read_dir(&root)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            ran.extend(name.strip_prefix("ran-").map(str::to_owned));
        }
        println!(
            "{}",
            json!({"run_project_code": run_project_code, "ran": ran, "ms": time, "answer": answer.text})
        );
        navigator.stop();
    }
    Ok(())
}

async fn sharing() -> Result<(), Failure> {
    let directory = tempfile::tempdir()?;
    let settings = Settings {
        idle_seconds: 4,
        ..Settings::default()
    };
    let navigator = Navigator::default();
    let mut targets = Vec::new();
    for name in ["one", "two", "three"] {
        let root = directory.path().canonicalize()?.join(name);
        small_project(&root)?;
        targets.push(Navigator::target(&root, &small_question())?);
    }
    let servers = || -> Result<usize, Failure> {
        let output = Command::new("pgrep")
            .args(["-c", "-P", &std::process::id().to_string(), "rust-analyzer"])
            .output()?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().parse()?)
    };
    let question = small_question();
    let ask = |target| navigator.ask(Tool::References, target, &question, &settings, true);
    let start = Instant::now();
    let (first, second) = tokio::join!(ask(&targets[0]), ask(&targets[0]));
    println!(
        "{}",
        json!({
            "step": "two callers, one project", "ms": milliseconds(start.elapsed()),
            "same": first.text == second.text, "servers": servers()?,
        })
    );
    for target in &targets[1..] {
        let start = Instant::now();
        let answer = ask(target).await;
        println!(
            "{}",
            json!({
                "step": "another project", "ms": milliseconds(start.elapsed()),
                "complete": answer.complete, "servers": servers()?,
                "mib": targets.iter().map(|target| {
                    navigator.memory(target).map(|bytes| bytes / 1024 / 1024)
                }).collect::<Vec<_>>(),
            })
        );
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    println!(
        "{}",
        json!({"step": "after the idle time", "servers": servers()?})
    );
    Ok(())
}
