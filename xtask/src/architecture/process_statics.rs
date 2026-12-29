//! What the program sets for its whole process must reach an installed plugin's library, which
//! has its own copy of every static.
//!
//! `bcode_process_state` holds what crosses. Every other static of the crates with such state is
//! listed here with why the library may use its own copy.

use std::collections::BTreeSet;
use std::path::Path;

use crate::{Result, workspace_root};

/// The crates whose state the program sets, or that reach the daemon with it.
const CRATES: &[&str] = &[
    "client",
    "config",
    "daemon-lifecycle",
    "ipc",
    "metrics",
    "process-state",
    "provider-auth",
];

/// Statics a library may have its own copy of, and why.
const OWN_COPY: &[(&str, &str, &str)] = &[
    (
        "config",
        "TUI_STATE_UPDATE",
        "orders writes of one image; another image is as another Bcode process",
    ),
    (
        "daemon-lifecycle",
        "ARTIFACT_BOOTSTRAP",
        "the program retains its own file; the library uses the carried pinned executable",
    ),
    (
        "daemon-lifecycle",
        "ARTIFACT_BOOTSTRAP_INITIALIZATION",
        "guards ARTIFACT_BOOTSTRAP",
    ),
    (
        "daemon-lifecycle",
        "HARNESS",
        "derived from the executable, which is the same",
    ),
    (
        "daemon-lifecycle",
        "HOST",
        "only applications that embed Bcode set it, and they run no command lines",
    ),
    (
        "daemon-lifecycle",
        "MEMO",
        "a cache; the files on disk decide",
    ),
    (
        "daemon-lifecycle",
        "PINNED_EXECUTABLE",
        "opened from the carried path and digest",
    ),
    (
        "daemon-lifecycle",
        "PINNED_EXECUTABLE_INITIALIZATION",
        "guards PINNED_EXECUTABLE",
    ),
    (
        "daemon-lifecycle",
        "PROBED_ARTIFACTS",
        "a cache; the executables decide",
    ),
    (
        "daemon-lifecycle",
        "RETAINED_ARTIFACT_PROVIDERS",
        "nothing registers a provider; one that does must be carried",
    ),
    (
        "ipc",
        "CURRENT_ARTIFACT_ID",
        "the carried identity of the program comes first",
    ),
    (
        "metrics",
        "CURRENT_METRICS_CONTEXT",
        "labels of the task that records, which is the library's own",
    ),
    (
        "metrics",
        "METRICS_EVENT_WRITERS",
        "only the daemon opens an event log",
    ),
    (
        "metrics",
        "RECORDER",
        "the startup report of the program, whose file has one writer",
    ),
    (
        "process-state",
        "CHANGES",
        "each image wakes its own readers",
    ),
    ("process-state", "STATE", "what crosses"),
    (
        "provider-auth",
        "STATE_LOCK",
        "orders writes of one image; a lock on the file orders the images",
    ),
];

/// Report statics of [`CRATES`] that are not listed, and listed ones that are gone.
pub(super) fn check(failures: &mut Vec<String>) -> Result<()> {
    let mut found = BTreeSet::new();
    for name in CRATES {
        let mut directories = vec![workspace_root().join("packages").join(name).join("src")];
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(directory)? {
                let path = entry?.path();
                if path.is_dir() {
                    directories.push(path);
                } else if !is_test(&path) && path.extension().is_some_and(|kind| kind == "rs") {
                    let source = std::fs::read_to_string(&path)?;
                    let names = statics(&source).into_iter();
                    found.extend(names.map(|item| (*name, item.to_owned())));
                }
            }
        }
    }
    let listed = OWN_COPY
        .iter()
        .map(|(name, item, _)| (*name, (*item).to_owned()))
        .collect::<BTreeSet<_>>();
    for (name, item) in found.difference(&listed) {
        failures.push(format!(
            "process state: {item} of packages/{name} is not carried into plugin libraries; keep \
             it in bcode_process_state, or list in {} why a library may have its own copy",
            file!()
        ));
    }
    for (name, item) in listed.difference(&found) {
        failures.push(format!(
            "process state: {item} of packages/{name} is gone; remove it from {}",
            file!()
        ));
    }
    Ok(())
}

fn is_test(path: &Path) -> bool {
    path.components().any(|part| part.as_os_str() == "tests")
        || path
            .file_stem()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "tests" || name.ends_with("_tests"))
}

/// Where a scan is in a top-level item that only tests have.
enum TestItem {
    None,
    /// Among its attributes and the lines before its block, if it has one.
    Header,
    Block,
}

/// The names of the statics in formatted `source`, but for top-level test items.
fn statics(source: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut test = TestItem::None;
    let mut lines = source.lines().peekable();
    while let Some(line) = lines.next() {
        test = match test {
            TestItem::None if line == "#[cfg(test)]" => TestItem::Header,
            TestItem::None => {
                found.extend(static_name(line.trim_start()));
                TestItem::None
            }
            TestItem::Header if line.ends_with('{') => TestItem::Block,
            TestItem::Header if line.ends_with(';') => TestItem::None,
            // Text in a string can also have a brace of its own; the block's is its last line.
            TestItem::Block if line == "}" && lines.peek().is_none_or(|next| next.is_empty()) => {
                TestItem::None
            }
            within => within,
        };
    }
    found
}

/// The name of the static that starts in `line`.
fn static_name(line: &str) -> Option<&str> {
    let line = match line.strip_prefix("pub") {
        Some(rest) if rest.starts_with('(') => rest.split_once(' ')?.1,
        Some(rest) => rest.trim_start(),
        None => line,
    };
    let name = line.strip_prefix("static ")?;
    let name = name.strip_prefix("mut ").unwrap_or(name);
    name.split_once(':').map(|(name, _)| name)
}

#[test]
fn finds_the_statics_of_a_program_and_not_of_its_tests() {
    let source = "static A: u8 = 0;\n\
        pub(crate) static B: Mutex<\n    u8,\n> = x;\n\
        #[cfg(test)]\nthread_local! {\n    static T: u8 = 0;\n}\n\n\
        fn f() {\n    static C: u8 = 0;\n}\n\
        #[cfg(test)]\nuse x;\n\
        pub static D: u8 = 0;\n\
        #[cfg(test)]\nmod tests {\n    use y;\n    const V: &str = \"{\n}\nx;\n\";\n    static U: u8 = 0;\n}\n";
    assert_eq!(statics(source), ["A", "B", "C", "D"]);
}
