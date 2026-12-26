//! Who owns the path of a Unix socket.
//!
//! A socket outlives the process that listened on it, and a refused connection does not prove that
//! the process is gone: macOS also refuses one when the queue of a living listener is full. So a
//! listener holds a lock on a file beside its socket for as long as it lives, and whoever replaces
//! or deletes a socket takes that lock first. The kernel releases it with the process.

use rustix::io::Errno;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};
use std::fs;
use std::io::{Error, ErrorKind, Result};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a starting listener waits for another process that holds the lock and does not listen.
const RESERVE_TIMEOUT: Duration = Duration::from_secs(2);

/// The lock on the path of one socket. Other sockets in the same directory are not affected.
#[derive(Debug)]
pub struct SocketLock {
    path: PathBuf,
    file: fs::File,
}

impl SocketLock {
    /// Take the lock, or return `None` when another process or listener holds it.
    fn try_acquire(socket: &Path) -> Result<Option<Self>> {
        let path = lock_path(socket);
        loop {
            let file = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(&path)?;
            if !is_locked(file.try_lock())? {
                return Ok(None);
            }
            // The last owner deletes the file, perhaps after it was opened here.
            if is_file_at(&file, &path)? {
                return Ok(Some(Self { path, file }));
            }
        }
    }
}

impl Drop for SocketLock {
    fn drop(&mut self) {
        // Something that cleans up old files may have deleted the file, and a successor may have
        // made and locked a new one. While the file is still this one, it is nobody else's.
        if is_file_at(&self.file, &self.path).unwrap_or(false) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn lock_path(socket: &Path) -> PathBuf {
    let mut path = socket.as_os_str().to_owned();
    path.push(".lock");
    path.into()
}

/// Whether `path` still names the open `file`.
fn is_file_at(file: &fs::File, path: &Path) -> Result<bool> {
    let opened = file.metadata()?;
    match fs::metadata(path) {
        Ok(current) => Ok((current.dev(), current.ino()) == (opened.dev(), opened.ino())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether an attempt took its lock, rather than finding it held.
fn is_locked(attempt: std::result::Result<(), fs::TryLockError>) -> Result<bool> {
    match attempt {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Make way for a listener at `socket`, which keeps the returned lock for as long as it lives.
///
/// # Errors
///
/// Returns an error when:
///
/// * another process listens on the socket, or holds its lock for longer than a short while; or
/// * the lock file or a dead socket cannot be examined or replaced.
pub fn reserve(socket: &Path) -> Result<SocketLock> {
    let deadline = Instant::now() + RESERVE_TIMEOUT;
    loop {
        let lock = SocketLock::try_acquire(socket)?;
        if has_listener(socket)? || (lock.is_none() && Instant::now() >= deadline) {
            return Err(Error::new(
                ErrorKind::AddrInUse,
                format!(
                    "refusing to replace live IPC socket {}; another bcode daemon is listening",
                    crate::display_from_current_dir(socket)
                ),
            ));
        }
        if let Some(lock) = lock {
            remove(socket)?;
            return Ok(lock);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Delete a socket whose listener is gone. Does nothing when one lives, or is just starting.
///
/// # Errors
///
/// Returns an error when the lock file or the socket cannot be examined or removed.
pub fn remove_dead_unix_socket(socket: &Path) -> Result<()> {
    if !socket.exists() {
        return Ok(());
    }
    if let Some(_lock) = SocketLock::try_acquire(socket)?
        && !has_listener(socket)?
    {
        remove(socket)?;
    }
    Ok(())
}

/// Whether a listener lives at `socket`, also one that takes no connections at the moment.
///
/// Processes that look at the same time do not disturb each other. One that is just replacing or
/// deleting a dead socket looks like a listener for a moment.
///
/// # Errors
///
/// Returns an error when the socket or its lock file cannot be examined.
pub fn unix_socket_has_owner(socket: &Path) -> Result<bool> {
    let has_lock = match fs::File::open(lock_path(socket)) {
        Ok(file) => !is_locked(file.try_lock_shared())?,
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    Ok(has_lock || has_listener(socket)?)
}

fn remove(socket: &Path) -> Result<()> {
    match fs::remove_file(socket) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Whether a connection is accepted or queued. This never waits: on Linux, a blocking `connect`
/// to a listener with a full queue would wait until that accepts one.
fn has_listener(socket: &Path) -> Result<bool> {
    if !socket.try_exists()? {
        return Ok(false);
    }
    // The listener binds a path too long for a socket address through the same alias.
    let address = bmux_socket_path::address(socket)?;
    let client = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    rustix::io::fcntl_setfd(&client, rustix::io::FdFlags::CLOEXEC)?;
    rustix::io::ioctl_fionbio(&client, true)?;
    match rustix::net::connect(&client, &SocketAddrUnix::new(&address)?) {
        Ok(()) | Err(Errno::AGAIN | Errno::INPROGRESS) => Ok(true),
        Err(Errno::CONNREFUSED | Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::{UnixListener, UnixStream};

    fn directory(name: &str) -> PathBuf {
        let path = PathBuf::from(format!("/tmp/bcode-us-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        path
    }

    /// A socket that refuses connections, as the one of a crashed daemon does.
    fn refusing_socket(path: &Path) {
        drop(UnixListener::bind(path).unwrap());
    }

    #[test]
    fn a_socket_that_refuses_connections_stays_while_its_owner_lives() {
        let directory = directory("refusing");
        let socket = directory.join("bcode-a.sock");
        refusing_socket(&socket);
        let owner = reserve(&socket).unwrap();
        assert!(!socket.exists(), "a dead socket makes way");
        refusing_socket(&socket);

        assert!(unix_socket_has_owner(&socket).unwrap());
        remove_dead_unix_socket(&socket).unwrap();
        assert!(socket.exists());
        let error = reserve(&socket).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AddrInUse);
        assert!(socket.exists());

        // Another socket in the directory is independent of it.
        drop(reserve(&directory.join("bcode-b.sock")).unwrap());

        drop(owner);
        assert!(!unix_socket_has_owner(&socket).unwrap());
        remove_dead_unix_socket(&socket).unwrap();
        // Neither the socket nor a lock file is left.
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn a_dead_socket_makes_way_on_a_path_longer_than_a_socket_address() {
        let directory = directory("long");
        let parent = directory.join("d".repeat(120));
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = parent.join("bcode-a.sock");
        let endpoint = crate::IpcEndpoint::unix_socket(&socket);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let _entered = runtime.enter();

        assert!(!unix_socket_has_owner(&socket).unwrap());
        let listener = crate::LocalIpcListener::bind(&endpoint).unwrap();
        assert!(has_listener(&socket).unwrap());
        assert!(crate::LocalIpcListener::bind(&endpoint).is_err());
        drop(listener);

        // A crash leaves the socket behind.
        let _ = fs::remove_file(&socket);
        refusing_socket(&bmux_socket_path::address(&socket).unwrap());
        assert!(socket.exists());
        assert!(!unix_socket_has_owner(&socket).unwrap());
        drop(crate::LocalIpcListener::bind(&endpoint).unwrap());

        let _ = fs::remove_file(&socket);
        refusing_socket(&bmux_socket_path::address(&socket).unwrap());
        remove_dead_unix_socket(&socket).unwrap();
        assert!(!socket.exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn looks_at_a_dead_socket_do_not_mistake_each_other_for_its_owner() {
        let directory = directory("looks");
        let socket = directory.join("bcode-a.sock");
        refusing_socket(&socket);
        // A crash leaves the lock file behind too.
        fs::write(lock_path(&socket), "").unwrap();
        let other_look = fs::File::open(lock_path(&socket)).unwrap();
        other_look.try_lock_shared().unwrap();

        assert!(!unix_socket_has_owner(&socket).unwrap());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn an_owner_whose_lock_file_was_deleted_leaves_the_one_of_its_successor() {
        let directory = directory("successor");
        let socket = directory.join("bcode-a.sock");
        let owner = reserve(&socket).unwrap();
        fs::remove_file(lock_path(&socket)).unwrap();
        let successor = reserve(&socket).unwrap();

        drop(owner);
        assert!(unix_socket_has_owner(&socket).unwrap());
        drop(successor);
        assert!(!lock_path(&socket).exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_listener_with_a_full_queue_counts_as_living_without_a_wait() {
        let directory = directory("full");
        let socket = directory.join("bcode-a.sock");
        let listener = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
        rustix::net::bind(&listener, &SocketAddrUnix::new(&socket).unwrap()).unwrap();
        rustix::net::listen(&listener, 0).unwrap();
        let _queued = UnixStream::connect(&socket).unwrap();

        // Without a lock, as one of an older version. macOS refuses here, so only Linux can tell.
        if cfg!(target_os = "linux") {
            assert!(unix_socket_has_owner(&socket).unwrap());
            assert_eq!(reserve(&socket).unwrap_err().kind(), ErrorKind::AddrInUse);
            remove_dead_unix_socket(&socket).unwrap();
            assert!(socket.exists());
        }
        fs::remove_dir_all(directory).unwrap();
    }
}
