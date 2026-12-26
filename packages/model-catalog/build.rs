use std::path::Path;

fn main() {
    println!("cargo:rerun-if-env-changed=BCODE_BUILD_GIT_REVISION");
    // Packagers building without `.git` supply the revision explicitly.
    let packaged = std::env::var("BCODE_BUILD_GIT_REVISION")
        .ok()
        .filter(|value| value.len() >= 8 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(|value| value[..7].to_ascii_lowercase());
    let hash = packaged.unwrap_or_else(|| {
        rerun_when_head_moves();
        git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".to_string())
    });

    println!("cargo:rustc-env=GIT_HASH={hash}");
}

/// Run again after a commit or checkout, also when it leaves this package unchanged.
fn rerun_when_head_moves() {
    let watch = |name: &str| {
        let path =
            git(&["rev-parse", "--git-path", name]).filter(|path| Path::new(path).exists())?;
        println!("cargo:rerun-if-changed={path}");
        Some(())
    };
    // A checkout writes `HEAD`. A commit writes only the branch, but also the log of `HEAD`.
    watch("HEAD");
    if watch("logs/HEAD").is_none() {
        // Without that log, watch the branch. It has no file of its own while it is packed.
        let branch = git(&["symbolic-ref", "-q", "HEAD"]);
        if branch.and_then(|branch| watch(&branch)).is_none() {
            watch("packed-refs");
            watch("refs/heads");
        }
    }
}

fn git(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}
