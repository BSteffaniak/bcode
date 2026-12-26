//! Handing the launch token of `bcode web` to a page that is hosted elsewhere.

use bcode_confined_fs::{Creation, Dir, OpenOptions, RenameMode};
use std::{
    ffi::OsStr,
    io::{self, Write as _},
    path::Path,
};

/// [`write`] once the server runs, which goes on for the browser on this computer if that fails.
pub fn write_or_report(path: &Path, token: &str) {
    if let Err(error) = write(path, token) {
        eprintln!(
            "Could not write the launch token to {}: {error}. A page hosted elsewhere cannot \
             connect; restart `bcode web` with another --launch-token-file.",
            path.display()
        );
    }
}

/// Write `token` as the only line of `path`, readable only by the current user.
///
/// The file is replaced as a whole, so its reader never sees a part of it, and a link in its place
/// is replaced rather than followed.
pub fn write(path: &Path, token: &str) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "expected the path of a file")
    })?;
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    // The user chose the directory, which may be a link, such as `/tmp` on macOS.
    let directory = Dir::open_following_links(directory)?;
    let staged = format!(".bcode-web-token-{}.tmp", uuid::Uuid::new_v4());
    let staged = OsStr::new(&staged);
    let mut file = directory.open_file(
        staged,
        OpenOptions::new()
            .write(true)
            .private(true)
            .creation(Creation::New),
    )?;
    let written = writeln!(file, "{token}").and_then(|()| file.sync_all());
    drop(file);
    let placed =
        written.and_then(|()| directory.rename(staged, &directory, name, RenameMode::Replace));
    if placed.is_err() {
        let _ = directory.remove_file(staged);
    }
    placed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_replaces_the_one_before_and_stays_private() {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("token");
        std::fs::write(&path, "from an earlier launch, and longer").expect("earlier file");
        write(&path, "secret").expect("write");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "secret\n");
        let file = std::fs::File::open(&path).expect("open");
        assert!(bcode_confined_fs::is_private(&file).expect("access"));
        drop(file);
        assert!(write(&directory.path().join("missing/token"), "secret").is_err());
        assert!(write(Path::new("/"), "secret").is_err());
        let left = std::fs::read_dir(directory.path()).expect("list").count();
        assert_eq!(left, 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_replaced_and_its_target_left_alone() {
        let directory = tempfile::tempdir().expect("directory");
        let (target, link) = (
            directory.path().join("target"),
            directory.path().join("link"),
        );
        std::fs::write(&target, "kept").expect("target");
        std::os::unix::fs::symlink(&target, &link).expect("link");
        write(&link, "secret").expect("write");
        assert_eq!(std::fs::read_to_string(&target).expect("target"), "kept");
        assert_eq!(std::fs::read_to_string(&link).expect("link"), "secret\n");
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_may_be_a_link() {
        let directory = tempfile::tempdir().expect("directory");
        let (target, link) = (directory.path().join("real"), directory.path().join("link"));
        std::fs::create_dir(&target).expect("target");
        std::os::unix::fs::symlink(&target, &link).expect("link");
        write(&link.join("token"), "secret").expect("write");
        let written = std::fs::read_to_string(target.join("token")).expect("token");
        assert_eq!(written, "secret\n");
    }
}
