//! Where the daemon's socket lives.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use crate::protocol::PROTOCOL;

/// Longest socket path every platform accepts (`sun_path` holds 104 bytes on macOS).
pub const SOCKET_PATH_LIMIT: usize = 100;

/// The default state directory: `$XDG_STATE_HOME/bcode-git`, else
/// `~/.local/state/bcode-git`.
#[must_use]
pub fn default_state_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("state"))
        })?;
    Some(base.join("bcode-git"))
}

/// The socket of this build's daemon under `state_dir`: `daemon/<identity>.sock`.
///
/// The identity covers the running executable (path, size and modification time) and the
/// protocol version. Each build thus has its own daemon, and a rebuilt binary starts a new
/// one while clients of the old build keep theirs. Socket paths are short, so when that one
/// would be too long it lives in `/tmp/bcode-git-<uid>/` instead, named after the state
/// directory (see [`short_socket_prefix`]) and the path it would have had.
#[must_use]
pub fn socket_path(state_dir: &Path) -> PathBuf {
    let preferred = state_dir
        .join("daemon")
        .join(format!("{:016x}.sock", identity()));
    if preferred.as_os_str().len() <= SOCKET_PATH_LIMIT {
        return preferred;
    }
    let mut hasher = std::hash::DefaultHasher::new();
    preferred.hash(&mut hasher);
    short_socket_dir().join(format!(
        "{}{:016x}.sock",
        short_socket_prefix(state_dir),
        hasher.finish()
    ))
}

/// How the names of `state_dir`'s sockets in [`short_socket_dir`] begin, so each state
/// directory finds only its own there.
#[must_use]
pub fn short_socket_prefix(state_dir: &Path) -> String {
    let mut hasher = std::hash::DefaultHasher::new();
    state_dir.hash(&mut hasher);
    format!("{:016x}-", hasher.finish())
}

/// Where sockets go whose preferred path is too long.
#[must_use]
pub fn short_socket_dir() -> PathBuf {
    PathBuf::from("/tmp").join(format!("bcode-git-{}", owner()))
}

/// The id of the user this process acts as, who owns the files it creates.
#[cfg(unix)]
pub(crate) fn owner() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(not(unix))]
const fn owner() -> u32 {
    0
}

/// Whether the socket file at `socket` is left over: there is one, and nothing listens on it.
///
/// Only a refused connection proves that. Any other failure to connect may come from a daemon
/// that lives.
///
/// # Errors
/// * [`std::io::Error`] when connecting fails in a way that proves nothing.
#[cfg(unix)]
pub(crate) fn stale(socket: &Path) -> std::io::Result<bool> {
    // macOS also refuses while a listener's queue is full, so one refusal is not enough.
    const TRIES: u32 = 3;
    for attempt in 1..=TRIES {
        match std::os::unix::net::UnixStream::connect(socket) {
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error)
                if error.kind() == std::io::ErrorKind::ConnectionRefused
                    // A file that is no socket.
                    || error.raw_os_error() == Some(rustix::io::Errno::NOTSOCK.raw_os_error()) => {}
            Err(error) => return Err(error),
        }
        if attempt < TRIES {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    Ok(true)
}

/// Create the socket's directory when missing and make sure only the current user can use
/// it, so nobody else can listen in its place.
///
/// # Errors
/// * [`std::io::Error`] when the directory cannot be created, or belongs to another user, or
///   others may use it and that cannot be changed.
#[cfg(unix)]
pub fn private_directory(socket: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
    let Some(directory) = socket.parent() else {
        return Ok(());
    };
    // Private from the start: the umask may let others use a directory made without a mode.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let metadata = std::fs::metadata(directory)?;
    if metadata.uid() != owner() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user", directory.display()),
        ));
    }
    if metadata.mode() & 0o077 != 0 {
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn identity() -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    PROTOCOL.hash(&mut hasher);
    if let Ok(executable) = std::env::current_exe() {
        executable.hash(&mut hasher);
        if let Ok(metadata) = std::fs::metadata(&executable) {
            metadata.len().hash(&mut hasher);
            if let Ok(modified) = metadata.modified() {
                modified.hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user is known without `HOME`, which services and cron jobs may lack. Runs itself
    /// again without it.
    #[cfg(unix)]
    #[test]
    fn the_user_is_known_without_a_home() {
        use std::os::unix::fs::MetadataExt as _;
        if std::env::var_os("HOME").is_some() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "paths::tests::the_user_is_known_without_a_home"])
                .env_remove("HOME")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{said}");
            assert!(said.contains("1 passed"), "{said}");
        }
        let state = tempfile::tempdir().unwrap();
        assert_eq!(owner(), std::fs::metadata(state.path()).unwrap().uid());
        private_directory(&state.path().join("daemon/test.sock")).unwrap();
    }

    #[test]
    fn sockets_stay_short_enough_to_bind() {
        let shallow = socket_path(Path::new("/home/me/.local/state/bcode-git"));
        assert!(shallow.starts_with("/home/me/.local/state/bcode-git/daemon"));
        let deep = Path::new("/very").join("deep/".repeat(40));
        let socket = socket_path(&deep);
        assert!(socket.starts_with("/tmp"));
        assert!(socket.as_os_str().len() <= SOCKET_PATH_LIMIT);
        // Each state directory keeps its own daemon, and finds it by name.
        assert_ne!(socket, socket_path(&deep.join("other")));
        let name = socket.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(&short_socket_prefix(&deep)));
        assert!(!name.starts_with(&short_socket_prefix(&deep.join("other"))));
    }
}
