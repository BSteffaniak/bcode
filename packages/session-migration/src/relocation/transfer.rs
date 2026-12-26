//! Verified, durable file transfer for session relocation.
//!
//! Nothing here follows a link inside a session tree, and nothing is skipped: an entry that
//! cannot be transferred faithfully is an error that names it.

use super::{MoveError, OpenArtifact, SessionRelocationBlock, abort_at_relocation_crash_boundary};
use bcode_confined_fs::{Dir, FileIdentity, RenameMode, sync_directory_path};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

/// Buffer size used for streaming relocation copies.
pub(super) const RELOCATION_BUFFER_BYTES: usize = 128 * 1024;

/// What one inventoried entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TreeEntryKind {
    Directory,
    File { bytes: u64 },
}

/// One entry below a tree root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TreeEntry {
    pub relative_path: PathBuf,
    pub kind: TreeEntryKind,
}

/// Total file bytes in an inventory.
pub(super) fn tree_bytes(entries: &[TreeEntry]) -> u64 {
    entries.iter().fold(0, |total, entry| match entry.kind {
        TreeEntryKind::Directory => total,
        TreeEntryKind::File { bytes } => total.saturating_add(bytes),
    })
}

/// Return whether anything, including a dangling link, exists at `path`.
pub(super) fn entry_exists(path: &Path) -> Result<bool, MoveError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(MoveError::io(path, error)),
    }
}

/// List every entry below `root`, sorted so that a directory precedes its contents.
///
/// `root` itself must be a real directory. A link or special file anywhere blocks the move.
pub(super) fn inventory(root: &Path) -> Result<Vec<TreeEntry>, MoveError> {
    let metadata = fs::symlink_metadata(root).map_err(|error| MoveError::io(root, error))?;
    if !metadata.is_dir() {
        return Err(unsupported(root, metadata.file_type()));
    }
    let mut entries = Vec::new();
    collect(root, root, &mut entries)?;
    Ok(entries)
}

fn collect(root: &Path, directory: &Path, entries: &mut Vec<TreeEntry>) -> Result<(), MoveError> {
    let mut children = fs::read_dir(directory)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|error| MoveError::io(directory, error))?;
    children.sort_by_key(fs::DirEntry::file_name);
    for child in children {
        let path = child.path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| MoveError::io(&path, error))?;
        let relative_path = path
            .strip_prefix(root)
            .map_err(|error| MoveError::io(&path, io::Error::other(error)))?
            .to_path_buf();
        if metadata.is_dir() {
            entries.push(TreeEntry {
                relative_path,
                kind: TreeEntryKind::Directory,
            });
            collect(root, &path, entries)?;
        } else if metadata.is_file() {
            entries.push(TreeEntry {
                relative_path,
                kind: TreeEntryKind::File {
                    bytes: metadata.len(),
                },
            });
        } else {
            return Err(unsupported(&path, metadata.file_type()));
        }
    }
    Ok(())
}

fn unsupported(path: &Path, file_type: fs::FileType) -> MoveError {
    let kind = if file_type.is_symlink() {
        "a symbolic link"
    } else if file_type.is_file() {
        "a file where a directory is expected"
    } else {
        "a special file"
    };
    MoveError::blocked(
        SessionRelocationBlock::UnsupportedFile,
        format!(
            "{} is {kind}, which relocation does not move; remove or replace it first",
            path.display()
        ),
    )
}

/// Identity of an existing directory.
pub(super) fn directory_identity(path: &Path) -> Result<FileIdentity, MoveError> {
    Dir::open_following_links(path)
        .and_then(|directory| directory.metadata())
        .map(|metadata| metadata.identity())
        .map_err(|error| MoveError::io(path, error))
}

pub(super) fn sync_directory(path: &Path) -> Result<(), MoveError> {
    sync_directory_path(path).map_err(|error| MoveError::io(path, error))
}

fn sync_file(path: &Path) -> Result<(), MoveError> {
    open_for_sync(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| MoveError::io(path, error))
}

/// Open a file so that its content and times can be synced, without changing its content.
#[cfg(not(windows))]
fn open_for_sync(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// Open a file so that its content and times can be synced, without changing its content.
///
/// Windows flushes only handles with write access, and refuses that access to a file with the
/// read-only attribute. The attribute applies to opening, so it is put back at once.
#[cfg(windows)]
fn open_for_sync(path: &Path) -> io::Result<File> {
    let open = || OpenOptions::new().read(true).write(true).open(path);
    let permissions = fs::metadata(path)?.permissions();
    if !permissions.readonly() {
        return open();
    }
    let mut writable = permissions.clone();
    writable.set_readonly(false);
    fs::set_permissions(path, writable)?;
    let file = open();
    fs::set_permissions(path, permissions)?;
    file
}

/// Sync everything in a tree that something else may have written.
pub(super) fn sync_tree(root: &Path) -> Result<(), MoveError> {
    for entry in inventory(root)? {
        let path = root.join(&entry.relative_path);
        match entry.kind {
            TreeEntryKind::Directory => sync_directory(&path)?,
            TreeEntryKind::File { .. } => sync_file(&path)?,
        }
    }
    sync_directory(root)
}

/// Create a directory and its missing ancestors so that they survive a power failure.
pub(super) fn create_durable_directory(path: &Path) -> Result<(), MoveError> {
    if path.is_dir() {
        return Ok(());
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if parent != Path::new(".") {
        create_durable_directory(parent)?;
    }
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(error) => return Err(MoveError::io(path, error)),
    }
    sync_directory(parent)
}

/// Rename without replacing anything at `to`.
///
/// Filesystems without that primitive get a check followed by a plain rename. The staging lock
/// and the caller's fence keep other relocations and owners out in between.
pub(super) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let split = |path: &Path| -> io::Result<(Dir, std::ffi::OsString)> {
        let invalid = || io::Error::new(ErrorKind::InvalidInput, "path has no parent or name");
        let parent = path.parent().ok_or_else(invalid)?;
        let name = path.file_name().ok_or_else(invalid)?;
        Ok((Dir::open_following_links(parent)?, name.to_owned()))
    };
    let (from_parent, from_name) = split(from)?;
    let (to_parent, to_name) = split(to)?;
    match from_parent.rename(&from_name, &to_parent, &to_name, RenameMode::NoReplace) {
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::Unsupported | ErrorKind::InvalidInput
            ) =>
        {
            match fs::symlink_metadata(to) {
                Ok(_) => Err(ErrorKind::AlreadyExists.into()),
                Err(error) if error.kind() == ErrorKind::NotFound => fs::rename(from, to),
                Err(error) => Err(error),
            }
        }
        result => result,
    }
}

/// Return whether a failed no-replace rename means that the destination was taken.
pub(super) fn is_occupied(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty
    )
}

/// Digest covering every path, entry kind, and file content of a tree.
struct TreeHasher(Sha256);

impl TreeHasher {
    fn new() -> Self {
        Self(Sha256::new())
    }

    fn entry(&mut self, path: &Path, content: Option<[u8; 32]>) {
        let path = path.as_os_str().as_encoded_bytes();
        self.0.update((path.len() as u64).to_le_bytes());
        self.0.update(path);
        self.0.update([u8::from(content.is_some())]);
        if let Some(content) = content {
            self.0.update(content);
        }
    }

    fn finish(self) -> String {
        hex::encode(self.0.finalize())
    }
}

/// Hash an inventoried tree by reading all of it.
pub(super) fn tree_digest(root: &Path, entries: &[TreeEntry]) -> Result<String, MoveError> {
    let mut hasher = TreeHasher::new();
    for entry in entries {
        let content = match entry.kind {
            TreeEntryKind::Directory => None,
            TreeEntryKind::File { .. } => Some(hash_file(&root.join(&entry.relative_path))?),
        };
        hasher.entry(&entry.relative_path, content);
    }
    Ok(hasher.finish())
}

/// Copy a whole tree to the new directory `destination`, sync it, and verify it by reading it back.
///
/// Returns the digest of the source as it was copied.
pub(super) fn copy_tree(
    source: &Path,
    destination: &Path,
    entries: &[TreeEntry],
) -> Result<String, MoveError> {
    fs::create_dir(destination).map_err(|error| MoveError::io(destination, error))?;
    let mut hasher = TreeHasher::new();
    for entry in entries {
        let to = destination.join(&entry.relative_path);
        let content = match entry.kind {
            TreeEntryKind::Directory => {
                fs::create_dir(&to).map_err(|error| MoveError::io(&to, error))?;
                None
            }
            TreeEntryKind::File { .. } => Some(copy_file(&source.join(&entry.relative_path), &to)?),
        };
        hasher.entry(&entry.relative_path, content);
    }
    finish_directories(source, destination, entries)?;
    abort_at_relocation_crash_boundary("before_verification");

    let digest = hasher.finish();
    let staged = inventory(destination)?;
    if staged != entries
        || inventory(source)? != entries
        || tree_digest(destination, &staged)? != digest
    {
        return Err(MoveError::Verification {
            path: source.to_path_buf(),
        });
    }
    Ok(digest)
}

/// Give every directory of a filled tree its final mode, and sync it.
///
/// Children first: a restrictive mode must not stop us from reaching them.
pub(super) fn finish_directories(
    source: &Path,
    destination: &Path,
    entries: &[TreeEntry],
) -> Result<(), MoveError> {
    for entry in entries.iter().rev() {
        if entry.kind == TreeEntryKind::Directory {
            finish_directory(
                &source.join(&entry.relative_path),
                &destination.join(&entry.relative_path),
            )?;
        }
    }
    finish_directory(source, destination)
}

fn finish_directory(source: &Path, destination: &Path) -> Result<(), MoveError> {
    let permissions = fs::metadata(source)
        .map_err(|error| MoveError::io(source, error))?
        .permissions();
    fs::set_permissions(destination, permissions)
        .map_err(|error| MoveError::io(destination, error))?;
    sync_directory(destination)
}

/// Copy one file with its permissions and modification time, sync it, and return its digest.
fn copy_file(source: &Path, destination: &Path) -> Result<[u8; 32], MoveError> {
    let mut reader = File::open(source).map_err(|error| MoveError::io(source, error))?;
    let metadata = reader
        .metadata()
        .map_err(|error| MoveError::io(source, error))?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|error| MoveError::io(destination, error))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; RELOCATION_BUFFER_BYTES];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| MoveError::io(source, error))?;
        if read == 0 {
            break;
        }
        writer
            .write_all(&buffer[..read])
            .map_err(|error| MoveError::io(destination, error))?;
        abort_at_relocation_crash_boundary("during_copy");
        hasher.update(&buffer[..read]);
    }
    let finish = || {
        if let Ok(modified) = metadata.modified() {
            writer.set_times(FileTimes::new().set_modified(modified))?;
        }
        writer.set_permissions(metadata.permissions())?;
        writer.sync_all()
    };
    finish().map_err(|error| MoveError::io(destination, error))?;
    Ok(hasher.finalize().into())
}

fn hash_file(path: &Path) -> Result<[u8; 32], MoveError> {
    File::open(path)
        .and_then(|mut file| hash_reader(&mut file))
        .map_err(|error| MoveError::io(path, error))
}

fn hash_reader(reader: &mut impl Read) -> io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; RELOCATION_BUFFER_BYTES];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(hasher.finalize().into());
        }
        hasher.update(&buffer[..read]);
    }
}

/// How a destination file relates to its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Comparison {
    Equal,
    /// The destination holds only the beginning of the source.
    Prefix,
    Different,
}

fn compare_files(source: &Path, destination: &Path) -> Result<Comparison, MoveError> {
    let open = |path: &Path| {
        File::open(path)
            .and_then(|file| {
                let metadata = bcode_confined_fs::file_metadata(&file)?;
                Ok((file, metadata))
            })
            .map_err(|error| MoveError::io(path, error))
    };
    let (source_file, source_metadata) = open(source)?;
    let (destination_file, destination_metadata) = open(destination)?;
    if source_metadata.identity() == destination_metadata.identity() {
        return Ok(Comparison::Equal);
    }
    if destination_metadata.len() > source_metadata.len() {
        return Ok(Comparison::Different);
    }
    let mut left = BufReader::with_capacity(RELOCATION_BUFFER_BYTES, source_file)
        .take(destination_metadata.len());
    let mut right = BufReader::with_capacity(RELOCATION_BUFFER_BYTES, destination_file);
    let mut expected = vec![0_u8; RELOCATION_BUFFER_BYTES];
    let mut actual = vec![0_u8; RELOCATION_BUFFER_BYTES];
    loop {
        let read = left
            .read(&mut expected)
            .map_err(|error| MoveError::io(source, error))?;
        if read == 0 {
            break;
        }
        right
            .read_exact(&mut actual[..read])
            .map_err(|error| MoveError::io(destination, error))?;
        if expected[..read] != actual[..read] {
            return Ok(Comparison::Different);
        }
    }
    Ok(if source_metadata.len() == destination_metadata.len() {
        Comparison::Equal
    } else {
        Comparison::Prefix
    })
}

/// Return whether every source entry exists with the same content at the destination.
///
/// Removing such a source loses nothing.
pub(super) fn is_contained(source: &Path, destination: &Path) -> Result<bool, MoveError> {
    let entries = inventory(source)?;
    let available = by_path(inventory(destination)?);
    if entries
        .iter()
        .any(|entry| available.get(&entry.relative_path) != Some(&entry.kind))
    {
        return Ok(false);
    }
    for entry in entries {
        if entry.kind != TreeEntryKind::Directory
            && compare_files(
                &source.join(&entry.relative_path),
                &destination.join(&entry.relative_path),
            )? != Comparison::Equal
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn by_path(entries: Vec<TreeEntry>) -> BTreeMap<PathBuf, TreeEntryKind> {
    entries
        .into_iter()
        .map(|entry| (entry.relative_path, entry.kind))
        .collect()
}

/// What one artifact path holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactKind {
    Directory,
    /// An artifact stored as its own bytes.
    File,
    /// An artifact stored in a directory of its own, such as a compressed one. Opaque here.
    Container,
}

/// List the artifacts below `root`, directories before their contents and containers as one.
fn list_artifacts(
    root: &Path,
    open: OpenArtifact,
) -> Result<BTreeMap<PathBuf, ArtifactKind>, MoveError> {
    let mut artifacts = BTreeMap::new();
    let mut container: Option<PathBuf> = None;
    for entry in inventory(root)? {
        if container
            .as_ref()
            .is_some_and(|container| entry.relative_path.starts_with(container))
        {
            continue;
        }
        let path = root.join(&entry.relative_path);
        let kind = match entry.kind {
            TreeEntryKind::File { .. } => ArtifactKind::File,
            TreeEntryKind::Directory => match open(&path) {
                Ok(None) => ArtifactKind::Directory,
                Ok(Some(_)) => ArtifactKind::Container,
                Err(error) if is_damage(&error) => ArtifactKind::Container,
                Err(error) => return Err(MoveError::io(&path, error)),
            },
        };
        if kind == ArtifactKind::Container {
            container = Some(entry.relative_path.clone());
        }
        artifacts.insert(entry.relative_path, kind);
    }
    Ok(artifacts)
}

/// Return whether stored content cannot be decoded, as opposed to not being reachable.
fn is_damage(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::InvalidData | ErrorKind::UnexpectedEof | ErrorKind::Unsupported
    )
}

fn compare_artifacts(
    source: &Path,
    source_kind: ArtifactKind,
    destination: &Path,
    destination_kind: ArtifactKind,
    open: OpenArtifact,
) -> Result<Comparison, MoveError> {
    match (source_kind, destination_kind) {
        (ArtifactKind::Directory, ArtifactKind::Directory) => return Ok(Comparison::Equal),
        (ArtifactKind::Directory, _) | (_, ArtifactKind::Directory) => {
            return Ok(Comparison::Different);
        }
        (ArtifactKind::File, ArtifactKind::File) => return compare_files(source, destination),
        (ArtifactKind::Container, ArtifactKind::Container)
            if is_contained(source, destination)? && is_contained(destination, source)? =>
        {
            return Ok(Comparison::Equal);
        }
        _ => {}
    }
    let digest = |path: &Path| match open(path).and_then(|content| {
        content
            .map(|mut content| hash_reader(&mut content))
            .transpose()
    }) {
        Ok(digest) => Ok(digest),
        // Content that cannot be read is equal to nothing.
        Err(error) if is_damage(&error) => Ok(None),
        Err(error) => Err(MoveError::io(path, error)),
    };
    let (expected, actual) = (digest(source)?, digest(destination)?);
    Ok(if expected.is_some() && expected == actual {
        Comparison::Equal
    } else {
        Comparison::Different
    })
}

/// What to do when the destination has something else in the place of an artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DifferingArtifact {
    /// Keep it under another name. For when no session at the destination refers to it.
    SetAside,
    /// Refuse to move the session.
    Conflict,
}

/// How to bring the artifacts at the destination up to date.
#[derive(Debug, Default)]
pub(super) struct ArtifactPlan {
    /// In the order of the paths, so that a directory precedes its contents.
    steps: Vec<ArtifactStep>,
}

#[derive(Debug)]
struct ArtifactStep {
    relative_path: PathBuf,
    kind: ArtifactKind,
    action: ArtifactAction,
}

#[derive(Debug)]
enum ArtifactAction {
    /// The destination already has it.
    Keep,
    Add,
    /// The destination has only its beginning.
    Complete,
    /// Rename what the destination has to this path, then add it.
    SetAside(PathBuf),
}

/// Compare the artifacts of both locations without changing anything.
///
/// The destination may already hold artifacts of this session: a move leaves them behind, and an
/// interrupted move may have published some. Equal artifacts are kept, whether raw or compressed,
/// and a file that holds only the beginning of its source is replaced by the whole.
pub(super) fn plan_artifacts(
    source: &Path,
    destination: &Path,
    open: OpenArtifact,
    differing: DifferingArtifact,
) -> Result<ArtifactPlan, MoveError> {
    let mut plan = ArtifactPlan::default();
    if !entry_exists(source)? {
        return Ok(plan);
    }
    let artifacts = list_artifacts(source, open)?;
    let available = if entry_exists(destination)? {
        list_artifacts(destination, open)?
    } else {
        BTreeMap::new()
    };
    let mut kept_paths = BTreeSet::new();
    for (relative_path, kind) in &artifacts {
        let action = match available.get(relative_path) {
            None => ArtifactAction::Add,
            Some(existing) => {
                let to = destination.join(relative_path);
                match compare_artifacts(&source.join(relative_path), *kind, &to, *existing, open)? {
                    Comparison::Equal => ArtifactAction::Keep,
                    Comparison::Prefix => ArtifactAction::Complete,
                    Comparison::Different if differing == DifferingArtifact::Conflict => {
                        return Err(artifact_conflict(&to));
                    }
                    Comparison::Different => {
                        let mut number = 1_u64;
                        let mut kept = kept_path(relative_path, number);
                        while artifacts.contains_key(&kept)
                            || available.contains_key(&kept)
                            || kept_paths.contains(&kept)
                        {
                            number += 1;
                            kept = kept_path(relative_path, number);
                        }
                        kept_paths.insert(kept.clone());
                        ArtifactAction::SetAside(kept)
                    }
                }
            }
        };
        plan.steps.push(ArtifactStep {
            relative_path: relative_path.clone(),
            kind: *kind,
            action,
        });
    }
    Ok(plan)
}

fn kept_path(relative_path: &Path, number: u64) -> PathBuf {
    let mut name = relative_path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".kept-{number}"));
    relative_path.with_file_name(name)
}

fn artifact_conflict(path: &Path) -> MoveError {
    MoveError::blocked(
        SessionRelocationBlock::DestinationConflict,
        format!(
            "the session at the destination has a different artifact at {}; move it away first",
            path.display()
        ),
    )
}

/// Copy one file next to its final place, verify it and sync it.
///
/// The system's own copy shares the blocks of both files where the filesystem can. They stay
/// separate files, so that a later change to one never reaches the other.
fn copy_artifact_file(source: &Path, staged: &Path) -> Result<(), MoveError> {
    fs::copy(source, staged).map_err(|error| MoveError::io(staged, error))?;
    let modified = fs::metadata(source).and_then(|metadata| metadata.modified());
    open_for_sync(staged)
        .and_then(|file| {
            if let Ok(modified) = modified {
                file.set_times(FileTimes::new().set_modified(modified))?;
            }
            file.sync_all()
        })
        .map_err(|error| MoveError::io(staged, error))?;
    if compare_files(source, staged)? != Comparison::Equal {
        return Err(MoveError::Verification {
            path: source.to_path_buf(),
        });
    }
    Ok(())
}

impl ArtifactPlan {
    /// Paths below the artifact directory where differing artifacts are kept.
    pub(super) fn kept_paths(&self) -> Vec<PathBuf> {
        self.steps
            .iter()
            .filter_map(|step| match &step.action {
                ArtifactAction::SetAside(kept) => Some(kept.clone()),
                _ => None,
            })
            .collect()
    }

    fn staged(staging: &Path, index: usize) -> PathBuf {
        staging.join(index.to_string())
    }

    /// Make complete, synced copies in staging of everything the destination needs.
    pub(super) fn stage(
        &self,
        source: &Path,
        destination: &Path,
        staging: &Path,
    ) -> Result<(), MoveError> {
        fs::create_dir(staging).map_err(|error| MoveError::io(staging, error))?;
        for (index, step) in self.steps.iter().enumerate() {
            let from = source.join(&step.relative_path);
            let staged = Self::staged(staging, index);
            match (&step.action, step.kind) {
                (_, ArtifactKind::Directory) => {}
                // Whoever wrote it may not have synced it.
                (ArtifactAction::Keep, _) => {
                    let kept = destination.join(&step.relative_path);
                    if kept.is_dir() {
                        sync_tree(&kept)?;
                    } else {
                        sync_file(&kept)?;
                    }
                }
                (_, ArtifactKind::File) => copy_artifact_file(&from, &staged)?,
                (_, ArtifactKind::Container) => {
                    fs::create_dir(&staged).map_err(|error| MoveError::io(&staged, error))?;
                    let entries = inventory(&from)?;
                    for entry in &entries {
                        let to = staged.join(&entry.relative_path);
                        match entry.kind {
                            TreeEntryKind::Directory => {
                                fs::create_dir(&to).map_err(|error| MoveError::io(&to, error))?;
                            }
                            TreeEntryKind::File { .. } => {
                                copy_artifact_file(&from.join(&entry.relative_path), &to)?;
                            }
                        }
                    }
                    finish_directories(&from, &staged, &entries)?;
                }
            }
        }
        sync_directory(staging)
    }

    /// Put the staged artifacts in place, durably.
    ///
    /// Each artifact appears whole. Until the session itself is published no reader looks here,
    /// and a repeated move accepts what is already in place.
    pub(super) fn publish(
        &self,
        source: &Path,
        destination: &Path,
        staging: &Path,
    ) -> Result<(), MoveError> {
        if !entry_exists(source)? {
            return Ok(());
        }
        if let Some(parent) = destination.parent() {
            create_durable_directory(parent)?;
        }
        create_private_directory(destination)?;
        for (index, step) in self.steps.iter().enumerate() {
            let to = destination.join(&step.relative_path);
            if let ArtifactAction::SetAside(kept) = &step.action {
                let kept = destination.join(kept);
                rename_no_replace(&to, &kept).map_err(|error| MoveError::io(&to, error))?;
                abort_at_relocation_crash_boundary("one_artifact_set_aside");
            }
            if step.kind == ArtifactKind::Directory {
                create_private_directory(&to)?;
                abort_at_relocation_crash_boundary("one_directory_created");
                continue;
            }
            let staged = Self::staged(staging, index);
            match step.action {
                ArtifactAction::Keep => continue,
                ArtifactAction::Complete => fs::rename(&staged, &to),
                ArtifactAction::Add | ArtifactAction::SetAside(_) => {
                    rename_no_replace(&staged, &to)
                }
            }
            .map_err(|error| MoveError::io(&to, error))?;
            abort_at_relocation_crash_boundary("one_artifact_published");
        }
        // Finish all of them, because an interrupted run may have created some.
        for step in self.steps.iter().rev() {
            if step.kind == ArtifactKind::Directory {
                finish_directory(
                    &source.join(&step.relative_path),
                    &destination.join(&step.relative_path),
                )?;
            }
        }
        finish_directory(source, destination)?;
        destination.parent().map_or(Ok(()), sync_directory)
    }
}

/// Create a directory that only its owner can enter until it gets its final mode.
fn create_private_directory(path: &Path) -> Result<(), MoveError> {
    match bcode_confined_fs::create_private_dir(path) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(MoveError::io(path, error)),
        _ => Ok(()),
    }
}
