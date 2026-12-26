//! A named executable given by a relative path: the program that was checked is the one that
//! starts, whatever the bridge's directory and `PATH` hold.
//!
//! This is its own test binary with one test because it changes the process's directory.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use bcode_session_bridge_runtime::{
    ActiveRuntime, NamedExecutable, RuntimeMode, RuntimeOptions, attach,
};

/// A bridge that greets as version `name` and then waits for the end of its input.
fn bcode(path: &Path, name: &str) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("directory");
    let hello = format!(
        r#"{{"frame":"response","id":1,"ok":{{"kind":"hello","version":4,"bridge_versions":{{"min":4,"max":4}},"bcode_version":"{name}"}}}}"#
    );
    let script = format!("#!/bin/sh\nread -r line\necho '{hello}'\nexec cat >/dev/null\n");
    std::fs::write(path, script).expect("script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("executable");
}

#[tokio::test]
async fn the_checked_program_is_the_started_program() {
    let root = tempfile::tempdir().expect("directory");
    let app = root.path().join("app");
    let project = root.path().join("project");
    bcode(&app.join("bcode"), "checked");
    bcode(&app.join("tools/bcode"), "checked");
    bcode(&project.join("bcode"), "other");
    bcode(&project.join("tools/bcode"), "other");
    std::env::set_current_dir(&app).expect("enter the application's directory");

    for named in ["bcode", "tools/bcode", "./tools/bcode"] {
        let options = RuntimeOptions {
            mode: RuntimeMode::Installed,
            named: NamedExecutable {
                flag: Some(PathBuf::from(named)),
                configured: None,
            },
            directory: Some(project.clone()),
            ..RuntimeOptions::new("test")
        };
        let attached = attach(&options).await.expect("attaches");
        assert_eq!(attached.client.hello().bcode_version, "checked", "{named}");
        let ActiveRuntime::Installed { executable } = attached.runtime() else {
            panic!("an installed Bcode serves");
        };
        assert!(executable.is_absolute(), "{}", executable.display());
        attached.client.close().await;
    }
}
