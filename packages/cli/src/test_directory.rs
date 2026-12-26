//! Temporary directories that may hold a socket whatever the umask is.

/// A new directory that only the current user can use. Bcode refuses to put its socket below a
/// directory that others can write to, which a umask of 002 makes of an ordinary temporary one.
pub fn private() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    builder.tempdir().expect("private temporary directory")
}
