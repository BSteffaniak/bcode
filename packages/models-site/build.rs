fn main() {
    println!("cargo:rerun-if-env-changed=BCODE_BUILD_GIT_REVISION");
    // Packagers building without `.git` supply the revision explicitly.
    let packaged = std::env::var("BCODE_BUILD_GIT_REVISION")
        .ok()
        .filter(|value| value.len() >= 8 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(|value| value[..7].to_ascii_lowercase());
    let hash = packaged.unwrap_or_else(|| {
        std::process::Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_else(|| "unknown".to_string())
    });

    println!("cargo:rustc-env=GIT_HASH={hash}");
}
