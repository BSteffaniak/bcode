//! Temporary directories that may hold a daemon's socket whatever the umask is.

/// A new directory that only the current user can use. The daemon refuses a socket anywhere
/// below a directory that others can write to, which a umask of 002 makes of an ordinary one.
pub fn private_directory() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    builder.tempdir().unwrap()
}
