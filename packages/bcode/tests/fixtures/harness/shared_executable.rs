//! One warmed copy of each generated fixture executable, shared by every test.
//!
//! The first execution of a new executable file waits while the operating system
//! validates it. On macOS that validation is queued system-wide: behind the scans of
//! other new files (such as the daemon images tests publish) a three-line script took
//! over three minutes to start, printing nothing. A fixture written into each test's
//! own directory paid that inside the daemon's native launch, under the client's
//! request deadline. So each distinct fixture is written once, beside the test
//! executable, and executed once untimed before any test uses it; tests link to it.

use std::io::{Read as _, Seek as _, Write as _};
use std::path::Path;

/// Link `link` to the shared, already-executed fixture executable with `contents`.
///
/// The first caller for given contents writes the file and runs it with
/// `warm_arguments`, untimed, under a lock every test process shares; later callers
/// find it in place and only link to it.
pub fn link_warm_executable(contents: &str, warm_arguments: &[&str], link: &Path) {
    use sha2::Digest as _;
    let directory = std::env::current_exe()
        .expect("test executable")
        .parent()
        .expect("test executable directory")
        .join("harness-fixture-executables");
    std::fs::create_dir_all(&directory).expect("shared fixture directory");
    let digest = hex::encode(sha2::Sha256::digest(contents.as_bytes()));
    let shared = directory.join(&digest[..32]);
    let mut lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(format!("{}.lock", &digest[..32])))
        .expect("shared fixture lock file");
    // Held until `lock` drops: one process writes and warms, the others wait for it.
    lock.lock().expect("shared fixture lock");
    let mut warmed = String::new();
    lock.read_to_string(&mut warmed)
        .expect("read shared fixture lock");
    if warmed != "warmed" || !shared.is_file() {
        let temporary = directory.join(format!("{}.tmp", &digest[..32]));
        std::fs::write(&temporary, contents).expect("write shared fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o700))
                .expect("shared fixture permissions");
        }
        std::fs::rename(&temporary, &shared).expect("publish shared fixture");
        let output = std::process::Command::new(&shared)
            .args(warm_arguments)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("warm shared fixture");
        assert!(output.status.success(), "warm shared fixture: {output:?}");
        lock.set_len(0).expect("truncate shared fixture lock");
        lock.rewind().expect("rewind shared fixture lock");
        lock.write_all(b"warmed")
            .expect("record shared fixture warm-up");
    }
    drop(lock);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&shared, link).expect("link shared fixture");
    #[cfg(not(unix))]
    std::fs::copy(&shared, link).expect("copy shared fixture");
}
