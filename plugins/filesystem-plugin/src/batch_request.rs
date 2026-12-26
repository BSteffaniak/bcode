//! Bounded validation of the portable multi-edit request before target access.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

const MAX_FILES: usize = 64;
const MAX_EDITS: usize = 1024;
const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const DEFAULT_MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;
const LIMIT_HINT: &str = "raise [plugins.config.\"bcode.filesystem\".multi_edit] \
max_file_bytes/max_batch_bytes or split the batch";
const SINGLE_FILE_LIMIT_HINT: &str =
    "raise [plugins.config.\"bcode.filesystem\".multi_edit] max_file_bytes";

/// Format a refusal explaining that a single-file edit target or edited result
/// exceeded `max_file_bytes`.
#[must_use]
pub fn single_file_limit_exceeded(subject: &str, max_file_bytes: usize) -> String {
    format!(
        "{subject}, over the per-file limit of {max_file_bytes} bytes; {SINGLE_FILE_LIMIT_HINT}"
    )
}

/// Read at most `limit` bytes from `handle` without unbounded allocation.
///
/// Checks `reported_len` before reserving and reads at most `limit + 1` bytes
/// in fixed chunks so growing or non-regular files cannot exhaust memory.
/// Returns the raw bytes and the underlying file handle for post-read metadata
/// checks.
///
/// # Errors
///
/// * `reported_len` or the stream length exceeds `limit`.
/// * The bounded buffer cannot be reserved.
/// * `check_cancel` returns an error.
/// * Reading from `handle` fails.
pub fn read_bounded_bytes(
    handle: std::fs::File,
    reported_len: u64,
    limit: usize,
    check_cancel: &impl Fn() -> Result<(), String>,
    on_exceeded: impl FnOnce(u64) -> String,
) -> Result<(Vec<u8>, std::fs::File), String> {
    use std::io::Read as _;
    if reported_len > limit as u64 {
        return Err(on_exceeded(reported_len));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(usize::try_from(reported_len).unwrap_or(limit))
        .map_err(|_| "cannot allocate bounded snapshot".to_owned())?;
    let mut reader = handle.take((limit as u64).saturating_add(1));
    let mut chunk = [0u8; 8 * 1024];
    loop {
        check_cancel()?;
        let read = reader.read(&mut chunk).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        let required = bytes.len() + read;
        if required > limit {
            return Err(on_exceeded(required as u64));
        }
        if required > bytes.capacity() {
            bytes
                .try_reserve_exact(required - bytes.len())
                .map_err(|_| "cannot allocate bounded snapshot".to_owned())?;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok((bytes, reader.into_inner()))
}

/// Open `path` and read its complete UTF-8 contents without exceeding
/// `max_file_bytes`.
///
/// # Errors
///
/// * Opening, inspecting, or reading `path` fails.
/// * The target file size or read stream exceeds `max_file_bytes`.
/// * Cancellation is requested during the read.
/// * The file is not valid UTF-8.
pub fn read_bounded_utf8_file(
    path: &Path,
    max_file_bytes: usize,
    cancelled: &impl Fn() -> bool,
) -> Result<String, String> {
    let handle = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let metadata = handle.metadata().map_err(|error| error.to_string())?;
    let (bytes, _) = read_bounded_bytes(
        handle,
        metadata.len(),
        max_file_bytes,
        &|| {
            if cancelled() {
                Err("edit cancelled before mutation".to_owned())
            } else {
                Ok(())
            }
        },
        |bytes| single_file_limit_exceeded(&format!("file is {bytes} bytes"), max_file_bytes),
    )?;
    String::from_utf8(bytes).map_err(|error| format!("cannot read UTF-8 snapshot: {error}"))
}

/// Memory bounds for the whole-file snapshots a multi-edit batch holds while it
/// validates and publishes. Edits must match and replace against complete files,
/// so these bound resident memory rather than the size of the requested change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotLimits {
    /// Largest target file, and largest edited result, in bytes.
    pub max_file_bytes: usize,
    /// Combined original and edited bytes retained across every file in a batch.
    pub max_batch_bytes: usize,
}

impl Default for SnapshotLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotLimitsDefinition {
    #[serde(default)]
    max_file_bytes: Option<u64>,
    #[serde(default)]
    max_batch_bytes: Option<u64>,
}

/// Read multi-edit snapshot limits from the filesystem plugin configuration.
///
/// Absent configuration uses the defaults.
///
/// # Errors
///
/// * The `multi_edit` table has unknown fields or non-integer values.
/// * A configured limit is zero.
pub fn snapshot_limits(config: &Value) -> Result<SnapshotLimits, String> {
    let Some(table) = config.get("multi_edit").filter(|value| !value.is_null()) else {
        return Ok(SnapshotLimits::default());
    };
    let definition: SnapshotLimitsDefinition = serde_json::from_value(table.clone())
        .map_err(|error| format!("invalid multi_edit settings: {error}"))?;
    let defaults = SnapshotLimits::default();
    let resolve = |value: Option<u64>, default: usize| match value {
        None => Ok(default),
        Some(0) => Err("multi_edit limits must be positive".to_owned()),
        Some(value) => Ok(usize::try_from(value).unwrap_or(usize::MAX)),
    };
    Ok(SnapshotLimits {
        max_file_bytes: resolve(definition.max_file_bytes, defaults.max_file_bytes)?,
        max_batch_bytes: resolve(definition.max_batch_bytes, defaults.max_batch_bytes)?,
    })
}

/// Filesystem-owned preparation envelope. Consumers must reject versions other
/// than 1 before interpreting targets; this is not a durable mutation receipt.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedBatch {
    #[serde(deserialize_with = "deserialize_version")]
    pub version: u32,
    pub request_digest: [u8; 32],
    #[serde(deserialize_with = "deserialize_targets")]
    pub targets: Vec<PreparedTarget>,
}

fn deserialize_targets<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<PreparedTarget>, D::Error> {
    struct Targets;
    impl<'de> serde::de::Visitor<'de> for Targets {
        type Value = Vec<PreparedTarget>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "1..={MAX_FILES} prepared targets")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<Self::Value, A::Error> {
            let mut targets = Vec::new();
            let mut paths = BTreeSet::new();
            let mut identities = BTreeSet::new();
            while let Some(target) = sequence.next_element::<PreparedTarget>()? {
                if targets.len() == MAX_FILES {
                    return Err(serde::de::Error::custom("too many prepared targets"));
                }
                if !target.path.is_absolute()
                    || target.path.file_name().is_none()
                    || target
                        .path
                        .components()
                        .any(|component| matches!(component, std::path::Component::ParentDir))
                    || target
                        .path
                        .to_str()
                        .is_none_or(|path| path.len() > MAX_PATH_BYTES || path.contains('\0'))
                {
                    return Err(serde::de::Error::custom("invalid prepared target path"));
                }
                if !paths.insert(target.path.clone()) || !identities.insert(target.identity()) {
                    return Err(serde::de::Error::custom("duplicate prepared target"));
                }
                targets.push(target);
            }
            if targets.is_empty() {
                return Err(serde::de::Error::custom(
                    "prepared targets must not be empty",
                ));
            }
            Ok(targets)
        }
    }
    deserializer.deserialize_seq(Targets)
}

fn deserialize_version<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let version = <u32 as serde::Deserialize>::deserialize(deserializer)?;
    if version != 1 {
        return Err(serde::de::Error::custom(
            "unsupported multi-edit preparation version",
        ));
    }
    Ok(version)
}

/// Canonical target identity captured from a no-follow open during preparation.
///
/// File IDs are split into 64-bit halves. High halves are nonzero only for 128-bit IDs
/// (such as Windows `ReFS`) and are omitted otherwise, preserving the established encoding.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedTarget {
    pub path: PathBuf,
    pub device: u64,
    pub inode: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub inode_high: u64,
    pub parent_device: u64,
    pub parent_inode: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub parent_inode_high: u64,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip predicates receive field references"
)]
const fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Volume and 128-bit file ID of one object.
type Identity = (u64, u64, u64);

#[allow(
    clippy::cast_possible_truncation,
    reason = "splits a 128-bit file ID exactly into its 64-bit halves"
)]
const fn identity_of(metadata: &bcode_confined_fs::Metadata) -> Identity {
    let identity = metadata.identity();
    let file = identity.file();
    (identity.volume(), file as u64, (file >> 64) as u64)
}

impl PreparedTarget {
    const fn identity(&self) -> Identity {
        (self.device, self.inode, self.inode_high)
    }

    const fn parent_identity(&self) -> Identity {
        (
            self.parent_device,
            self.parent_inode,
            self.parent_inode_high,
        )
    }

    /// Whether `file` and `parent` are exactly the prepared objects.
    fn matches(
        &self,
        file: &bcode_confined_fs::Metadata,
        parent: &bcode_confined_fs::Metadata,
    ) -> bool {
        identity_of(file) == self.identity() && identity_of(parent) == self.parent_identity()
    }
}

/// Validate the already-decoded request, then resolve its targets and capture their identities.
/// Transport-level JSON allocation limits remain the invocation host's concern.
pub fn prepare(arguments: &Value, root: Option<&Path>) -> Result<PreparedBatch, String> {
    validate(arguments)?;
    let files = arguments["files"].as_array().expect("validated files");
    let mut seen = BTreeSet::new();
    let mut identities = BTreeSet::new();
    let mut paths = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        let path = Path::new(file["path"].as_str().expect("validated path"));
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.ok_or_else(|| "relative paths require workspace host context".to_owned())?
                .join(path)
        };
        let canonical = absolute
            .canonicalize()
            .map_err(|error| format!("file {}: {error}", index + 1))?;
        if canonical
            .to_str()
            .is_none_or(|path| path.len() > MAX_PATH_BYTES)
        {
            return Err(format!(
                "file {}: canonical target is not UTF-8 or exceeds the path budget and cannot be represented in policy facts",
                index + 1
            ));
        }
        if !seen.insert(canonical.clone()) {
            return Err(format!("file {}: duplicate canonical target", index + 1));
        }
        let target =
            validate_target(&canonical).map_err(|error| format!("file {}: {error}", index + 1))?;
        if !identities.insert(target.identity()) {
            return Err(format!("file {}: duplicate file identity", index + 1));
        }
        paths.push(target);
    }
    Ok(PreparedBatch {
        version: 1,
        request_digest: request_digest(arguments),
        targets: paths,
    })
}

// Hash validated semantic fields rather than JSON formatting or map ordering.
fn request_digest(arguments: &Value) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let mut digest = Sha256::new();
    for file in arguments["files"].as_array().expect("validated files") {
        let edits = file["edits"].as_array().expect("validated edits");
        digest.update((edits.len() as u64).to_le_bytes());
        for text in std::iter::once(file["path"].as_str().expect("validated path")).chain(
            edits.iter().flat_map(|edit| {
                [
                    edit["old_text"].as_str().expect("validated search"),
                    edit["new_text"].as_str().expect("validated replacement"),
                ]
            }),
        ) {
            digest.update((text.len() as u64).to_le_bytes());
            digest.update(text.as_bytes());
        }
    }
    digest.finalize().into()
}

/// Verify request binding and reopen prepared identities without mutating files.
/// Publication must still recheck identities and snapshots under coordination.
#[cfg(test)]
pub fn verify(arguments: &Value, descriptor: &PreparedBatch) -> Result<(), String> {
    verify_cancellable(arguments, descriptor, SnapshotLimits::default(), &|| false)
}

/// Screen a batch while observing cancellation between bounded read chunks.
#[cfg(test)]
pub fn verify_cancellable(
    arguments: &Value,
    descriptor: &PreparedBatch,
    limits: SnapshotLimits,
    cancelled: &impl Fn() -> bool,
) -> Result<(), String> {
    collect_snapshots(arguments, descriptor, limits, cancelled).map(|_| ())
}

fn collect_snapshots(
    arguments: &Value,
    descriptor: &PreparedBatch,
    limits: SnapshotLimits,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<Snapshot>, String> {
    check_cancelled(cancelled)?;
    validate(arguments)?;
    if descriptor.version != 1
        || descriptor.request_digest != request_digest(arguments)
        || descriptor.targets.len()
            != arguments["files"]
                .as_array()
                .expect("validated files")
                .len()
    {
        return Err("multi-edit request does not match its preparation".to_owned());
    }
    let mut snapshots = Vec::with_capacity(descriptor.targets.len());
    let mut budget = SnapshotBudget::new(limits);
    for (index, target) in descriptor.targets.iter().enumerate() {
        let current = validate_target(&target.path)
            .map_err(|error| format!("file {}: {error}", index + 1))?;
        if current.identity() != target.identity()
            || current.parent_identity() != target.parent_identity()
        {
            return Err(format!(
                "file {}: prepared target identity changed",
                index + 1
            ));
        }
        check_cancelled(cancelled)?;
        snapshots.push(
            validate_snapshot(&arguments["files"][index], target, &mut budget, cancelled)
                .map_err(|error| format!("file {}: {error}", index + 1))?,
        );
    }
    for (index, (snapshot, target)) in snapshots.iter().zip(&descriptor.targets).enumerate() {
        snapshot
            .recheck(target, cancelled)
            .map_err(|error| format!("file {}: {error}", index + 1))?;
    }
    Ok(snapshots)
}

/// Execute an authorized batch while the caller holds mutation coordination.
/// Validation failures publish nothing; later failures never undo prior commits.
#[cfg(test)]
pub fn execute(
    arguments: &Value,
    descriptor: &PreparedBatch,
    cancelled: &(impl Fn() -> bool + Sync),
) -> Result<Value, String> {
    crate::tests::settled(execute_with_changes(
        arguments,
        descriptor,
        SnapshotLimits::default(),
        cancelled,
        &tests::Retain(|_, _: &str, _: &str| Value::Null),
    ))
}

/// Keeps the texts of a committed change the outcome leaves out.
pub trait RetainChange: Sync {
    /// Keep both texts of file `index`, and answer where they are.
    fn retain(&self, index: usize, old: &str, new: &str) -> impl Future<Output = Value> + Send;
}

/// Retain omitted committed changes through the caller's bounded artifact boundary.
/// Retention failure must not change publication outcomes or trigger a retry.
pub async fn execute_with_changes(
    arguments: &Value,
    descriptor: &PreparedBatch,
    limits: SnapshotLimits,
    cancelled: &(impl Fn() -> bool + Sync),
    retained: &impl RetainChange,
) -> Result<Value, String> {
    let mut snapshots = collect_snapshots(arguments, descriptor, limits, cancelled)?;
    let mut stopped = false;
    let mut outcomes = Vec::with_capacity(snapshots.len());
    let mut change_bytes_remaining = 64 * 1024;
    for (index, (snapshot, target)) in snapshots.iter_mut().zip(&descriptor.targets).enumerate() {
        let (status, error) = if stopped {
            ("not_attempted", None)
        } else if cancelled() {
            stopped = true;
            ("cancelled", None)
        } else {
            match snapshot.publish(target, cancelled) {
                Ok(PublicationOutcome::Committed) => ("committed", None),
                Ok(PublicationOutcome::Unchanged) => ("unchanged", None),
                Ok(PublicationOutcome::Unknown(error)) => {
                    stopped = true;
                    ("unknown", Some(error))
                }
                Err(error) => {
                    stopped = true;
                    (
                        if cancelled() { "cancelled" } else { "failed" },
                        Some(error),
                    )
                }
            }
        };
        let mut change = if status == "committed" {
            bounded_change(
                &snapshot.source,
                &snapshot.output,
                &mut change_bytes_remaining,
            )
        } else {
            Value::Null
        };
        if change["omitted"] == true {
            change["retained"] = retained
                .retain(index, &snapshot.source, &snapshot.output)
                .await;
        }
        let edits = matches!(status, "committed" | "unchanged")
            .then(|| verified_edit_previews(&snapshot.source, &arguments["files"][index]["edits"]));
        outcomes.push(serde_json::json!({"path": target.path, "status": status, "error": error, "change": change, "edit_previews": edits}));
    }
    Ok(serde_json::json!({"version": 1, "is_error": stopped, "files": outcomes}))
}

/// Per-edit fragments from the validated immutable snapshot, in request order.
/// The request's aggregate text bound applies; unchanged gaps consume no space.
fn verified_edit_previews(source: &str, edits: &Value) -> Value {
    let edits = edits.as_array().expect("validated edits");
    let mut ordered: Vec<_> = edits
        .iter()
        .enumerate()
        .map(|(index, edit)| {
            let old = edit["old_text"].as_str().expect("validated search");
            let start = source.find(old).expect("verified unique match");
            (
                start,
                index,
                old,
                edit["new_text"].as_str().expect("validated replacement"),
            )
        })
        .collect();
    ordered.sort_unstable_by_key(|&(start, ..)| start);
    let mut previews = vec![Value::Null; edits.len()];
    let mut source_offset = 0;
    let mut old_line = 1;
    let mut new_line = 1;
    for (start, index, old, new) in ordered {
        let gap_lines = source[source_offset..start]
            .bytes()
            .filter(|&byte| byte == b'\n')
            .count();
        old_line += gap_lines;
        new_line += gap_lines;
        previews[index] = serde_json::json!({
            "old_text": old, "new_text": new,
            "old_start_line": old_line, "new_start_line": new_line
        });
        old_line += old.bytes().filter(|&byte| byte == b'\n').count();
        new_line += new.bytes().filter(|&byte| byte == b'\n').count();
        source_offset = start + old.len();
    }
    serde_json::json!({"version": 1, "edits": previews})
}

/// Produce an exact whole-file unified diff in linear time and bounded space.
/// Fixed labels avoid interpreting untrusted paths as patch headers. This is a
/// presentation artifact, not an alternate mutation interface or a minimal diff.
pub fn retained_diff(source: &str, output: &str) -> String {
    use std::fmt::Write as _;
    let old_lines = source.split_inclusive('\n').count();
    let new_lines = output.split_inclusive('\n').count();
    let mut diff = String::new();
    let _ = writeln!(
        diff,
        "--- before\n+++ after\n@@ -{},{} +{},{} @@",
        usize::from(old_lines != 0),
        old_lines,
        usize::from(new_lines != 0),
        new_lines
    );
    for (prefix, text) in [('-', source), ('+', output)] {
        for line in text.split_inclusive('\n') {
            diff.push(prefix);
            diff.push_str(line);
            if !line.ends_with('\n') {
                diff.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    diff
}

/// Exact changed region after excluding identical whole-line prefixes/suffixes.
/// Never truncate changed text: oversized regions retain their source artifacts.
fn bounded_change(source: &str, output: &str, remaining: &mut usize) -> Value {
    let mut prefix = 0;
    let mut start_line = 1;
    for (old, new) in source
        .split_inclusive('\n')
        .zip(output.split_inclusive('\n'))
    {
        if old != new || !old.ends_with('\n') {
            break;
        }
        prefix += old.len();
        start_line += 1;
    }
    let old_tail = &source[prefix..];
    let new_tail = &output[prefix..];
    let mut suffix = 0;
    for (old, new) in old_tail
        .split_inclusive('\n')
        .rev()
        .zip(new_tail.split_inclusive('\n').rev())
    {
        if old != new {
            break;
        }
        suffix += old.len();
    }
    let old_region = &old_tail[..old_tail.len() - suffix];
    let new_region = &new_tail[..new_tail.len() - suffix];
    let bytes = old_region.len().saturating_add(new_region.len());
    if bytes > 16 * 1024 || bytes > *remaining {
        return serde_json::json!({"omitted": true, "reason": "display_budget", "old_bytes": source.len(), "new_bytes": output.len()});
    }
    *remaining -= bytes;
    serde_json::json!({"omitted": false, "old_text": old_region, "new_text": new_region, "old_start_line": start_line, "new_start_line": start_line})
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<(), String> {
    if cancelled() {
        Err("multi-edit cancelled before mutation".to_owned())
    } else {
        Ok(())
    }
}

/// In-memory execution data, never serialized into session history.
struct Snapshot {
    source: String,
    output: String,
    parent: bcode_confined_fs::Dir,
    /// Released immediately before publication; see `Snapshot::publish`.
    file: Option<std::fs::File>,
    permissions: std::fs::Permissions,
    metadata: std::fs::Metadata,
}

/// Whether file metadata is unchanged, also when observed through a reopened handle.
/// Identity and link counts are compared separately through confined metadata.
fn metadata_unchanged(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.size() == after.size()
            && before.mode() == after.mode()
            && before.uid() == after.uid()
            && before.gid() == after.gid()
            && before.nlink() == after.nlink()
            && before.mtime() == after.mtime()
            && before.mtime_nsec() == after.mtime_nsec()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        before.file_size() == after.file_size()
            && before.file_attributes() == after.file_attributes()
            && before.creation_time() == after.creation_time()
            && before.last_write_time() == after.last_write_time()
    }
}

fn confined_metadata(file: &std::fs::File) -> Result<bcode_confined_fs::Metadata, String> {
    bcode_confined_fs::file_metadata(file).map_err(|error| error.to_string())
}

enum PublicationOutcome {
    Unchanged,
    Committed,
    Unknown(String),
}

impl Snapshot {
    fn publish(
        &mut self,
        target: &PreparedTarget,
        cancelled: &impl Fn() -> bool,
    ) -> Result<PublicationOutcome, String> {
        self.recheck(target, cancelled)?;
        if self.source == self.output {
            return Ok(PublicationOutcome::Unchanged);
        }
        let staged = super::confined::StagedFile::create(
            &self.parent,
            self.output.as_bytes(),
            self.permissions.clone(),
            cancelled,
        )
        .map_err(|error| error.to_string())?;
        self.recheck(target, cancelled)?;
        // Windows cannot replace a file this process holds open unless the volume supports
        // POSIX rename semantics, which FAT, exFAT, and many network shares do not. The
        // identity was verified immediately above and the rename replaces the name anyway.
        self.file = None;
        let publication = staged
            .publish(
                target.path.file_name().ok_or("missing target name")?,
                self.output.as_bytes(),
                cancelled,
            )
            .map_err(|error| error.to_string())?;
        Ok(match publication {
            super::confined::Publication::Committed => PublicationOutcome::Committed,
            super::confined::Publication::Unknown(error) => PublicationOutcome::Unknown(format!(
                "publication outcome unknown; inspect target before retrying: {error}"
            )),
        })
    }

    fn recheck(
        &self,
        target: &PreparedTarget,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), String> {
        use std::io::Read as _;
        check_cancelled(cancelled)?;
        let current = validate_target(&target.path)?;
        let parent = self.parent.metadata().map_err(|error| error.to_string())?;
        let snapshot_file = self.file.as_ref().ok_or("snapshot was already published")?;
        let file = confined_metadata(snapshot_file)?;
        if !current.matches(&file, &parent) || file.link_count() != 1 {
            return Err("snapshot identity changed".to_owned());
        }
        let file_permissions = snapshot_file
            .metadata()
            .map_err(|error| error.to_string())?
            .permissions();
        if file_permissions != self.permissions {
            return Err("snapshot permissions changed".to_owned());
        }
        let (reopened_parent, reopened) =
            super::confined::open_target(&target.path).map_err(|error| error.to_string())?;
        let reopened_parent = reopened_parent
            .metadata()
            .map_err(|error| error.to_string())?;
        let metadata = confined_metadata(&reopened)?;
        if metadata.identity() != file.identity()
            || reopened_parent.identity() != parent.identity()
            || metadata.link_count() != 1
        {
            return Err("snapshot identity changed".to_owned());
        }
        let mut reader = reopened.take(self.source.len() as u64 + 1);
        let mut chunk = [0u8; 8192];
        let mut offset = 0;
        loop {
            check_cancelled(cancelled)?;
            let count = reader.read(&mut chunk).map_err(|error| error.to_string())?;
            if count == 0 {
                break;
            }
            if self.source.as_bytes().get(offset..offset + count) != Some(&chunk[..count]) {
                return Err("snapshot content changed".to_owned());
            }
            offset += count;
        }
        if offset != self.source.len() {
            return Err("snapshot content changed".to_owned());
        }
        let after = reader
            .get_ref()
            .metadata()
            .map_err(|error| error.to_string())?;
        if after.permissions() != self.permissions
            || confined_metadata(reader.get_ref())?.link_count() != 1
        {
            return Err("snapshot permissions or links changed".to_owned());
        }
        if !metadata_unchanged(&self.metadata, &after) {
            return Err("snapshot metadata changed".to_owned());
        }
        Ok(())
    }
}

/// Remaining batch memory for retained snapshots under configured limits.
struct SnapshotBudget {
    limits: SnapshotLimits,
    remaining: usize,
}

impl SnapshotBudget {
    const fn new(limits: SnapshotLimits) -> Self {
        Self {
            limits,
            remaining: limits.max_batch_bytes,
        }
    }

    /// Bytes the next allocation may use: the smaller of the file limit and what
    /// remains of the batch.
    fn available(&self) -> usize {
        self.limits.max_file_bytes.min(self.remaining)
    }

    /// Explain which limit `subject` exceeds; `per_file` selects the file limit.
    fn exceeded(&self, subject: &str, per_file: bool) -> String {
        let SnapshotLimits {
            max_file_bytes,
            max_batch_bytes,
        } = self.limits;
        if per_file {
            format!(
                "{subject}, over the multi-edit per-file limit of {max_file_bytes} bytes; \
                 {LIMIT_HINT}"
            )
        } else {
            format!(
                "{subject}, but only {} of the {max_batch_bytes}-byte multi-edit batch \
                 limit remain (original and edited text both count); {LIMIT_HINT}",
                self.remaining
            )
        }
    }

    /// Explain which limit a `bytes`-sized snapshot or result exceeds.
    fn exceeded_by(&self, what: &str, bytes: u64) -> String {
        self.exceeded(
            &format!("{what} is {bytes} bytes"),
            bytes > self.limits.max_file_bytes as u64,
        )
    }

    fn consume(&mut self, what: &str, bytes: usize) -> Result<(), String> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or_else(|| self.exceeded_by(what, bytes as u64))?;
        Ok(())
    }
}

// Publication must still acquire coordination before constructing these snapshots.
fn validate_snapshot(
    file: &Value,
    target: &PreparedTarget,
    budget: &mut SnapshotBudget,
    cancelled: &impl Fn() -> bool,
) -> Result<Snapshot, String> {
    let (parent, handle) =
        super::confined::open_target(&target.path).map_err(|error| error.to_string())?;
    let metadata = handle.metadata().map_err(|error| error.to_string())?;
    let confined = confined_metadata(&handle)?;
    let parent_metadata = parent.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file()
        || confined.link_count() != 1
        || !target.matches(&confined, &parent_metadata)
    {
        return Err("prepared target identity changed".to_owned());
    }
    let limit = budget.available();
    let (source, handle) = read_bounded_bytes(
        handle,
        metadata.len(),
        limit,
        &|| check_cancelled(cancelled),
        |bytes| budget.exceeded_by("file", bytes),
    )?;
    let after = handle.metadata().map_err(|error| error.to_string())?;
    if !metadata_unchanged(&metadata, &after) {
        return Err("snapshot metadata changed during read".to_owned());
    }
    let source = String::from_utf8(source)
        .map_err(|error| format!("cannot read UTF-8 snapshot: {error}"))?;
    budget.consume("file", source.capacity())?;
    let edits = file["edits"]
        .as_array()
        .expect("validated edits")
        .iter()
        .map(|edit| {
            (
                edit["old_text"].as_str().expect("validated search"),
                edit["new_text"].as_str().expect("validated replacement"),
            )
        })
        .collect::<Vec<_>>();
    let output_limit = budget.available();
    let (output, _) = super::replacement::replace_snapshot_cancellable(
        &source,
        &edits,
        output_limit,
        false,
        cancelled,
    )
    .map_err(|error| {
        if error.starts_with("replacement output exceeds") {
            budget.exceeded(
                &format!("edited result exceeds {output_limit} bytes"),
                output_limit == budget.limits.max_file_bytes,
            )
        } else {
            error
        }
    })?;
    check_cancelled(cancelled)?;
    budget.consume("edited result", output.capacity())?;
    Ok(Snapshot {
        source,
        output,
        parent,
        file: Some(handle),
        permissions: metadata.permissions(),
        metadata,
    })
}

// Preparation screens metadata through a no-follow handle. Execution must
// independently reopen and compare authorized identities before publication.
fn validate_target(path: &Path) -> Result<PreparedTarget, String> {
    let (parent_metadata, metadata) = super::confined::open_target(path)
        .and_then(|(parent, file)| {
            Ok((parent.metadata()?, bcode_confined_fs::file_metadata(&file)?))
        })
        .map_err(|error| error.to_string())?;
    if metadata.kind() != bcode_confined_fs::EntryKind::File {
        return Err("multi-edit requires a regular file".to_owned());
    }
    if metadata.link_count() != 1 {
        return Err("multi-edit does not support hard-linked targets".to_owned());
    }
    let (device, inode, inode_high) = identity_of(&metadata);
    let (parent_device, parent_inode, parent_inode_high) = identity_of(&parent_metadata);
    Ok(PreparedTarget {
        path: path.to_path_buf(),
        device,
        inode,
        inode_high,
        parent_device,
        parent_inode,
        parent_inode_high,
    })
}

fn validate(arguments: &Value) -> Result<(), String> {
    let object = arguments
        .as_object()
        .ok_or("multi-edit arguments must be an object")?;
    if object.len() != 1 {
        return Err("multi-edit accepts only files".to_owned());
    }
    let files = arguments["files"]
        .as_array()
        .ok_or("files must be an array")?;
    if files.is_empty() || files.len() > MAX_FILES {
        return Err(format!("files must contain 1..={MAX_FILES} entries"));
    }
    let mut edit_count = 0usize;
    let mut text_bytes = 0usize;
    for (file_index, file) in files.iter().enumerate() {
        let label = format!("file {}", file_index + 1);
        let object = file
            .as_object()
            .ok_or_else(|| format!("{label}: expected an object"))?;
        if object.len() != 2 || !object.contains_key("path") || !object.contains_key("edits") {
            return Err(format!("{label}: expected only path and edits"));
        }
        let path = file["path"]
            .as_str()
            .ok_or_else(|| format!("{label}: path must be a string"))?;
        if path.is_empty() || path.len() > MAX_PATH_BYTES || path.contains('\0') {
            return Err(format!(
                "{label}: path must contain 1..={MAX_PATH_BYTES} bytes without NUL"
            ));
        }
        let edits = file["edits"]
            .as_array()
            .ok_or_else(|| format!("{label}: edits must be an array"))?;
        if edits.is_empty() || edits.len() > MAX_EDITS - edit_count {
            return Err(format!(
                "{label}: nonempty edits required; batch limit is {MAX_EDITS}"
            ));
        }
        edit_count += edits.len();
        for (edit_index, edit) in edits.iter().enumerate() {
            let label = format!("{label}, edit {}", edit_index + 1);
            let object = edit
                .as_object()
                .ok_or_else(|| format!("{label}: expected an object"))?;
            if object.len() != 2
                || !object.contains_key("old_text")
                || !object.contains_key("new_text")
            {
                return Err(format!("{label}: expected only old_text and new_text"));
            }
            for key in ["old_text", "new_text"] {
                let text = edit[key]
                    .as_str()
                    .ok_or_else(|| format!("{label}: {key} must be a string"))?;
                if key == "old_text" && text.is_empty() {
                    return Err(format!("{label}: old_text must not be empty"));
                }
                if text.len() > MAX_TEXT_BYTES - text_bytes {
                    return Err(format!(
                        "{label}: batch replacement text exceeds {MAX_TEXT_BYTES} bytes"
                    ));
                }
                text_bytes += text.len();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn retained_diff_preserves_line_endings_and_missing_final_newline() {
        assert_eq!(
            super::retained_diff("a\r\n界", "b\n"),
            "--- before\n+++ after\n@@ -1,2 +1,1 @@\n-a\r\n-界\n\\ No newline at end of file\n+b\n"
        );
        assert_eq!(
            super::retained_diff("", "x"),
            "--- before\n+++ after\n@@ -0,0 +1,1 @@\n+x\n\\ No newline at end of file\n"
        );
        assert_eq!(
            super::retained_diff("x\n", ""),
            "--- before\n+++ after\n@@ -1,1 +0,0 @@\n-x\n"
        );
        let text = "\n".repeat(100_000);
        assert!(super::retained_diff(&text, &text).len() <= 2 * (text.len() + text.len()) + 128);
    }

    use super::*;
    use crate::tests::settled;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Change texts kept by a function.
    pub struct Retain<F>(pub F);

    impl<F: Fn(usize, &str, &str) -> Value + Sync> RetainChange for Retain<F> {
        fn retain(&self, index: usize, old: &str, new: &str) -> impl Future<Output = Value> + Send {
            std::future::ready(self.0(index, old, new))
        }
    }

    #[test]
    fn compact_changes_preserve_insertions_deletions_and_final_newlines() {
        for (old, new, expected_old, expected_new, start) in [
            ("a\nb\n", "a\nx\nb\n", "", "x\n", 2),
            ("a\nx\nb\n", "a\nb\n", "x\n", "", 2),
            ("a\n尾", "a\n尾\n", "尾", "尾\n", 2),
            ("a\n尾\n", "a\n尾", "尾\n", "尾", 2),
            ("\u{feff}a\r\nx\n", "\u{feff}a\r\ny\n", "x\n", "y\n", 2),
            ("", "🙂", "", "🙂", 1),
            ("🙂", "", "🙂", "", 1),
        ] {
            let mut budget = 64 * 1024;
            let change = bounded_change(old, new, &mut budget);
            assert_eq!(change["omitted"], false);
            assert_eq!(change["old_text"], expected_old);
            assert_eq!(change["new_text"], expected_new);
            assert_eq!(change["old_start_line"], start);
            assert_eq!(change["new_start_line"], start);
            assert_eq!(budget, 64 * 1024 - expected_old.len() - expected_new.len());
        }
        let mut budget = 1;
        let change = bounded_change("same\nold\n", "same\nnew\n", &mut budget);
        assert_eq!(change["omitted"], true);
        assert_eq!(budget, 1, "omitted pairs must not consume display budget");
    }

    #[test]
    fn localized_large_file_change_keeps_exact_lines_and_offsets() {
        let prefix = "same\r\n".repeat(5000);
        let suffix = "尾\n".repeat(5000);
        let mut budget = 64 * 1024;
        let change = super::bounded_change(
            &format!("{prefix}old\r\n{suffix}"),
            &format!("{prefix}new\n{suffix}"),
            &mut budget,
        );
        assert_eq!(change["omitted"], false);
        assert_eq!(change["old_text"], "old\r\n");
        assert_eq!(change["new_text"], "new\n");
        assert_eq!(change["old_start_line"], 5001);
        assert_eq!(change["new_start_line"], 5001);
        assert_eq!(budget, 64 * 1024 - 9);
    }

    #[test]
    fn omitted_committed_changes_retain_exact_sources_without_changing_outcome() {
        let root = crate::tests::temp_dir("batch-retained-change");
        let path = root.join("large");
        let old = format!("{}needle", "unchanged".repeat(2000));
        std::fs::write(&path, &old).unwrap();
        let request = json!({"files":[{"path":path,"edits":[{"old_text":"needle","new_text":"replacement"}]}]});
        let descriptor = prepare(&request, None).unwrap();
        let calls = AtomicUsize::new(0);
        let outcome = settled(execute_with_changes(
            &request,
            &descriptor,
            SnapshotLimits::default(),
            &|| false,
            &Retain(|index, before: &str, after: &str| {
                calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(index, 0);
                assert_eq!(before, old);
                assert_eq!(after, std::fs::read_to_string(&path).unwrap());
                json!({"old":{"unavailable":true},"new":{"unavailable":true}})
            }),
        ))
        .unwrap();
        assert_eq!(calls.into_inner(), 1);
        assert_eq!(outcome["files"][0]["status"], "committed");
        assert_eq!(outcome["is_error"], false);
        assert_eq!(
            outcome["files"][0]["change"]["retained"]["old"]["unavailable"],
            true
        );
    }

    #[test]
    fn execution_validates_whole_batch_and_accounts_for_commits_and_cancellation() {
        let root = crate::tests::temp_dir("batch-execution");
        let paths = [root.join("first"), root.join("second"), root.join("third")];
        for path in &paths {
            std::fs::write(path, "alpha beta\r\n").unwrap();
        }
        let request = json!({"files": paths.iter().map(|path| json!({
            "path": path,
            "edits": [{"old_text":"beta","new_text":"gamma"}, {"old_text":"alpha","new_text":"beta"}]
        })).collect::<Vec<_>>()});
        let mut invalid = request.clone();
        invalid["files"][2]["edits"][0]["old_text"] = json!("missing");
        let descriptor = prepare(&invalid, None).unwrap();
        assert!(execute(&invalid, &descriptor, &|| false).is_err());
        for path in &paths {
            assert_eq!(std::fs::read(path).unwrap(), b"alpha beta\r\n");
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 3);
        let descriptor = prepare(&request, None).unwrap();
        let outcome = execute(&request, &descriptor, &|| {
            std::fs::read(&paths[0]).unwrap() == b"beta gamma\r\n"
        })
        .unwrap();
        assert_eq!(outcome["files"][0]["status"], "committed");
        assert_eq!(outcome["files"][1]["status"], "cancelled");
        assert_eq!(outcome["files"][2]["status"], "not_attempted");
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"beta gamma\r\n");
        for path in &paths[1..] {
            assert_eq!(std::fs::read(path).unwrap(), b"alpha beta\r\n");
        }
        std::fs::write(&paths[0], "alpha beta\r\n").unwrap();
        let descriptor = prepare(&request, None).unwrap();
        let outcome = execute(&request, &descriptor, &|| false).unwrap();
        assert_eq!(outcome["is_error"], false);
        for (index, path) in paths.iter().enumerate() {
            assert_eq!(outcome["files"][index]["status"], "committed");
            assert_eq!(std::fs::read(path).unwrap(), b"beta gamma\r\n");
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 3);
        for path in paths {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn stale_later_target_stops_batch_without_undoing_committed_files() {
        let root = crate::tests::temp_dir("batch-partial-stale");
        let paths = [root.join("first"), root.join("second"), root.join("third")];
        for path in &paths {
            std::fs::write(path, b"original").unwrap();
        }
        let request = json!({"files": paths.iter().map(|path| json!({
            "path": path, "edits": [{"old_text":"original", "new_text":"replacement"}]
        })).collect::<Vec<_>>()});
        let descriptor = prepare(&request, None).unwrap();
        let changed = AtomicBool::new(false);
        let outcome = execute(&request, &descriptor, &|| {
            if !changed.load(Ordering::SeqCst)
                && std::fs::read(&paths[0]).unwrap() == b"replacement"
            {
                std::fs::write(&paths[1], b"external").unwrap();
                changed.store(true, Ordering::SeqCst);
            }
            false
        })
        .unwrap();
        assert!(changed.load(Ordering::SeqCst));
        assert_eq!(outcome["is_error"], true);
        assert_eq!(outcome["files"][0]["status"], "committed");
        assert_eq!(outcome["files"][1]["status"], "failed");
        assert!(
            outcome["files"][1]["error"]
                .as_str()
                .unwrap()
                .contains("changed")
        );
        assert_eq!(outcome["files"][2]["status"], "not_attempted");
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"replacement");
        assert_eq!(std::fs::read(&paths[1]).unwrap(), b"external");
        assert_eq!(std::fs::read(&paths[2]).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 3);
        for path in paths {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn change_display_budget_keeps_complete_pairs_or_explicitly_omits() {
        let mut remaining = 10;
        let change = bounded_change("旧\r\n", "新\r\n", &mut remaining);
        assert_eq!(change["old_text"], "旧\r\n");
        assert_eq!(change["new_text"], "新\r\n");
        assert_eq!(remaining, 0);
        assert_eq!(bounded_change("a", "b", &mut remaining)["omitted"], true);
        let mut remaining = 64 * 1024;
        let oversized = "x".repeat(16 * 1024 + 1);
        let omitted = bounded_change(&oversized, "", &mut remaining);
        assert_eq!(omitted["omitted"], true);
        assert!(omitted.get("old_text").is_none());
        assert_eq!(remaining, 64 * 1024);
    }

    fn prepare_paths(arguments: &Value, root: Option<&Path>) -> Result<Vec<PathBuf>, String> {
        prepare(arguments, root).map(|batch| {
            batch
                .targets
                .into_iter()
                .map(|target| target.path)
                .collect()
        })
    }

    #[test]
    fn preparation_detects_parent_replacement_even_when_file_inode_is_preserved() {
        let root = crate::tests::temp_dir("batch-parent-identity");
        let parent = root.join("parent");
        let moved = root.join("moved");
        std::fs::create_dir(&parent).unwrap();
        let path = parent.join("target");
        std::fs::write(&path, "original").unwrap();
        let request =
            json!({"files":[{"path":path,"edits":[{"old_text":"original","new_text":"new"}]}]});
        let first = prepare(&request, None).unwrap();
        std::fs::rename(&parent, &moved).unwrap();
        std::fs::create_dir(&parent).unwrap();
        std::fs::rename(moved.join("target"), &path).unwrap();
        let second = prepare(&request, None).unwrap();
        assert_eq!(first.targets[0].inode, second.targets[0].inode);
        assert_ne!(
            first.targets[0].parent_inode,
            second.targets[0].parent_inode
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(parent).unwrap();
        std::fs::remove_dir(moved).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn snapshot_rejects_mutation_during_initial_read() {
        let root = crate::tests::temp_dir("batch-read-race");
        let path = root.join("file");
        std::fs::write(&path, "original").unwrap();
        let request =
            json!({"files":[{"path":path,"edits":[{"old_text":"original","new_text":"new"}]}]});
        let prepared = prepare(&request, None).unwrap();
        let polls = std::cell::Cell::new(0);
        let result = validate_snapshot(
            &request["files"][0],
            &prepared.targets[0],
            &mut SnapshotBudget::new(SnapshotLimits::default()),
            &|| {
                polls.set(polls.get() + 1);
                if polls.get() == 2 {
                    // The first chunk has been read. Grow the same inode before EOF.
                    use std::io::Write as _;
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .unwrap()
                        .write_all(b" appended externally")
                        .unwrap();
                }
                false
            },
        );
        let Err(error) = result else {
            panic!("accepted changing snapshot");
        };
        assert!(error.contains("metadata changed during read"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "original appended externally"
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn snapshot_budget_accounts_for_retained_allocations() {
        let root = crate::tests::temp_dir("batch-allocation-budget");
        let path = root.join("file");
        std::fs::write(&path, "original").unwrap();
        let request =
            json!({"files":[{"path":path,"edits":[{"old_text":"original","new_text":"new"}]}]});
        let prepared = prepare(&request, None).unwrap();
        let limits = |max_batch_bytes| SnapshotLimits {
            max_file_bytes: 1024,
            max_batch_bytes,
        };
        let mut budget = SnapshotBudget::new(limits(1024));
        let snapshot = validate_snapshot(
            &request["files"][0],
            &prepared.targets[0],
            &mut budget,
            &|| false,
        )
        .unwrap();
        assert_eq!(
            budget.remaining + snapshot.source.capacity() + snapshot.output.capacity(),
            1024
        );
        let error = validate_snapshot(
            &request["files"][0],
            &prepared.targets[0],
            &mut SnapshotBudget::new(limits(10)),
            &|| false,
        )
        .err()
        .unwrap();
        assert!(error.contains("10-byte multi-edit batch limit"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        drop(snapshot);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn retained_snapshot_detects_external_content_changes() {
        let root = crate::tests::temp_dir("batch-stale");
        let path = root.join("file");
        std::fs::write(&path, "original").unwrap();
        let request =
            json!({"files":[{"path":path,"edits":[{"old_text":"original","new_text":"new"}]}]});
        let prepared = prepare(&request, None).unwrap();
        let snapshot = validate_snapshot(
            &request["files"][0],
            &prepared.targets[0],
            &mut SnapshotBudget::new(SnapshotLimits::default()),
            &|| false,
        )
        .unwrap();
        assert_eq!(snapshot.output, "new");
        snapshot.recheck(&prepared.targets[0], &|| false).unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            let changed = std::fs::Permissions::from_mode(snapshot.permissions.mode() ^ 0o100);
            std::fs::set_permissions(&path, changed).unwrap();
            assert!(
                snapshot
                    .recheck(&prepared.targets[0], &|| false)
                    .unwrap_err()
                    .contains("permissions")
            );
            // Ensure the restore is a distinct metadata transition even on filesystems
            // whose timestamp resolution coalesces immediate chmod operations.
            let changed_time =
                snapshot.metadata.modified().unwrap() + std::time::Duration::from_secs(1);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(changed_time)
                .unwrap();
            std::fs::set_permissions(&path, snapshot.permissions.clone()).unwrap();
            assert!(
                snapshot
                    .recheck(&prepared.targets[0], &|| false)
                    .unwrap_err()
                    .contains("metadata changed")
            );
        }
        std::fs::write(&path, "modified").unwrap();
        assert!(
            snapshot
                .recheck(&prepared.targets[0], &|| false)
                .unwrap_err()
                .contains("content changed")
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn snapshot_validation_rejects_later_invalid_edit_without_writes() {
        let root = crate::tests::temp_dir("batch-snapshots");
        let first = root.join("first");
        let second = root.join("second");
        let original = "\u{feff}one\r\ntwo\nlast";
        std::fs::write(&first, original).unwrap();
        std::fs::write(&second, "other").unwrap();
        let request = json!({"files":[
            {"path":first,"edits":[{"old_text":"one","new_text":"ONE"}]},
            {"path":second,"edits":[{"old_text":"absent","new_text":"new"}]}
        ]});
        let descriptor = prepare(&request, None).unwrap();
        let polls = std::cell::Cell::new(0usize);
        let cancelled = || {
            polls.set(polls.get() + 1);
            polls.get() >= 4
        };
        assert!(
            verify_cancellable(&request, &descriptor, SnapshotLimits::default(), &cancelled)
                .unwrap_err()
                .contains("cancelled")
        );
        assert_eq!(std::fs::read_to_string(&first).unwrap(), original);
        assert!(
            verify(&request, &descriptor)
                .unwrap_err()
                .contains("file 2")
        );
        assert_eq!(std::fs::read_to_string(&first).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "other");
        let mut valid = request;
        valid["files"][1]["edits"][0]["old_text"] = json!("other");
        verify(&valid, &prepare(&valid, None).unwrap()).unwrap();
        std::fs::write(&second, vec![b'x'; 1025]).unwrap();
        let small = SnapshotLimits {
            max_file_bytes: 1024,
            max_batch_bytes: 1 << 20,
        };
        let error = verify_cancellable(&valid, &prepare(&valid, None).unwrap(), small, &|| false)
            .unwrap_err();
        assert!(
            error.contains(
                "file 2: file is 1025 bytes, over the multi-edit per-file limit of 1024 bytes"
            ),
            "{error}"
        );
        assert!(error.contains("max_file_bytes"), "{error}");
        std::fs::remove_file(first).unwrap();
        std::fs::remove_file(second).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn verified_fragments_preserve_request_order_and_adjust_line_numbers() {
        let source = format!("first\n{}last\n", "unchanged\n".repeat(20_000));
        let previews = super::verified_edit_previews(
            &source,
            &serde_json::json!([
                {"old_text":"last", "new_text":"最後 👩‍💻"},
                {"old_text":"first", "new_text":"one\ntwo"}
            ]),
        );
        let edits = previews["edits"].as_array().unwrap();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0]["old_text"], "last");
        assert_eq!(edits[0]["old_start_line"], 20_002);
        assert_eq!(edits[0]["new_start_line"], 20_003);
        assert_eq!(edits[1]["old_start_line"], 1);
        assert_eq!(edits[1]["new_start_line"], 1);
        assert!(!previews.to_string().contains("unchanged"));
    }

    #[test]
    fn verified_fragments_do_not_apply_the_legacy_inline_diff_budget() {
        let old = "x".repeat(20_000);
        let new = "y".repeat(20_000);
        let previews = super::verified_edit_previews(
            &old,
            &serde_json::json!([
                {"old_text":old, "new_text":new}
            ]),
        );
        assert_eq!(previews["edits"][0]["old_text"], old);
        assert_eq!(previews["edits"][0]["new_text"], new);
    }

    #[test]
    fn descriptor_rejects_unknown_versions_and_fields() {
        let target = json!({"path":std::env::temp_dir().join("target"),"device":1,"inode":2,"parent_device":1,"parent_inode":3});
        for count in [0, MAX_FILES + 1] {
            assert!(
                serde_json::from_value::<PreparedBatch>(json!({
                    "version":1,"request_digest":vec![0u8;32],"targets":vec![target.clone(); count]
                }))
                .is_err()
            );
        }
        assert!(
            serde_json::from_value::<PreparedBatch>(json!({
                "version":1,"request_digest":vec![0u8;32],"targets":(0..MAX_FILES).map(|index| json!({
                    "path":std::env::temp_dir().join(format!("target-{index}")),"device":1,"inode":index,
                    "parent_device":1,"parent_inode":3
                })).collect::<Vec<_>>()
            }))
            .is_ok()
        );
        for path in [
            "relative".to_owned(),
            "/../target".to_owned(),
            "/".to_owned(),
            format!("/{}", "x".repeat(MAX_PATH_BYTES)),
            "/nul\0".to_owned(),
        ] {
            let mut invalid = target.clone();
            invalid["path"] = json!(path);
            assert!(
                serde_json::from_value::<PreparedBatch>(
                    json!({"version":1,"request_digest":vec![0u8;32],"targets":[invalid]})
                )
                .is_err()
            );
        }
        let mut alias = target.clone();
        alias["path"] = json!("/other");
        assert!(
            serde_json::from_value::<PreparedBatch>(
                json!({"version":1,"request_digest":vec![0u8;32],"targets":[target,alias]})
            )
            .is_err()
        );
        for version in [0, 2, u32::MAX] {
            assert!(
                serde_json::from_value::<PreparedBatch>(json!({
                    "version":version,"targets":[target.clone()]
                }))
                .unwrap_err()
                .to_string()
                .contains("unsupported multi-edit preparation version")
            );
        }
        assert!(
            serde_json::from_value::<PreparedBatch>(json!({
                "version":1,"targets":[],"unexpected":true
            }))
            .is_err()
        );
    }

    // macOS filesystems reject invalid UTF-8 filenames at creation time.
    #[cfg(target_os = "linux")]
    #[test]
    fn rejects_non_utf8_canonical_policy_path() {
        use std::os::unix::ffi::OsStringExt as _;
        let root = crate::tests::temp_dir("batch-non-utf8");
        let target = root.join(std::ffi::OsString::from_vec(vec![b'f', 0xff]));
        std::fs::write(&target, "original").unwrap();
        let alias = root.join("utf8-alias");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let request =
            json!({"files":[{"path":alias,"edits":[{"old_text":"original","new_text":"new"}]}]});
        assert!(
            prepare(&request, None)
                .unwrap_err()
                .contains("cannot be represented in policy facts")
        );
        std::fs::remove_file(alias).unwrap();
        std::fs::remove_file(target).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn descriptor_retains_identity_and_distinguishes_replacement() {
        let root = crate::tests::temp_dir("batch-identity");
        let path = root.join("target");
        std::fs::write(&path, "same contents").unwrap();
        let request =
            json!({"files":[{"path":path,"edits":[{"old_text":"same","new_text":"new"}]}]});
        let first = prepare(&request, None).unwrap();
        let encoded = serde_json::to_value(&first).unwrap();
        let decoded: PreparedBatch = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.targets[0].inode, first.targets[0].inode);
        verify(&request, &decoded).unwrap();
        let mut changed = request.clone();
        changed["files"][0]["edits"][0]["new_text"] = json!("different");
        assert!(
            verify(&changed, &decoded)
                .unwrap_err()
                .contains("does not match")
        );
        changed = request.clone();
        changed["files"][0]["path"] = json!(root.join("other"));
        assert!(
            verify(&changed, &decoded)
                .unwrap_err()
                .contains("does not match")
        );
        let replacement = root.join("replacement");
        std::fs::write(&replacement, "same contents").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(
            verify(&request, &decoded)
                .unwrap_err()
                .contains("identity changed")
        );
        let second = prepare(&request, None).unwrap();
        assert_ne!(
            (first.targets[0].device, first.targets[0].inode),
            (second.targets[0].device, second.targets[0].inode)
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn canonical_targets_reject_aliases_hard_links_and_directories() {
        let root = super::super::tests::temp_dir("batch-targets");
        let file = root.join("target");
        std::fs::write(&file, "original").unwrap();
        let entry =
            |path: &Path| json!({"path":path,"edits":[{"old_text":"original","new_text":"new"}]});
        let request = json!({"files":[entry(Path::new("target"))]});
        assert_eq!(
            prepare_paths(&request, Some(&root)).unwrap(),
            vec![file.canonicalize().unwrap()]
        );
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&file, &alias).unwrap();
        assert!(
            prepare_paths(&json!({"files":[entry(&file),entry(&alias)]}), None)
                .unwrap_err()
                .contains("file 2: duplicate canonical target")
        );
        assert!(
            prepare_paths(&json!({"files":[entry(&root)]}), None)
                .unwrap_err()
                .contains("regular file")
        );
        let hard_link = root.join("hard-link");
        std::fs::hard_link(&file, &hard_link).unwrap();
        assert!(
            prepare_paths(&request, Some(&root))
                .unwrap_err()
                .contains("hard-linked")
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
        std::fs::remove_file(hard_link).unwrap();
        std::fs::remove_file(alias).unwrap();
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn validates_all_files_before_access() {
        let request = json!({"files":[
            {"path":"/missing/target", "edits":[{"old_text":"a","new_text":"b"}]},
            {"path":"second", "edits":[{"old_text":"","new_text":"b"}]}
        ]});
        assert!(
            prepare_paths(&request, None)
                .unwrap_err()
                .contains("file 2, edit 1")
        );
    }

    #[test]
    fn rejects_shapes_and_enforces_aggregate_budgets() {
        for request in [
            json!({"files":[]}),
            json!({"files":[{"path":"a","edits":[]}]}),
            json!({"files":[{"path":"a","edits":[{"old_text":"x","new_text":1}]}]}),
        ] {
            assert!(validate(&request).is_err());
        }
        let file = json!({"path":"a","edits":[{"old_text":"x","new_text":""}]});
        assert!(validate(&json!({"files":vec![file; MAX_FILES + 1]})).is_err());
        let edit = json!({"old_text":"x","new_text":""});
        assert!(
            validate(&json!({"files":[{"path":"a","edits":vec![edit; MAX_EDITS + 1]}]})).is_err()
        );
        assert!(
            validate(&json!({"files":[{"path":"a","edits":[
            {"old_text":"x","new_text":"z".repeat(MAX_TEXT_BYTES)}]}]}))
            .is_err()
        );
    }

    #[test]
    fn small_multi_edit_succeeds_on_multi_megabyte_file() {
        let root = crate::tests::temp_dir("batch-large-file");
        let path = root.join("large.rs");
        let filler = "// filler line that keeps the file large\n".repeat(120_000);
        let original =
            format!("fn first() {{}}\n{filler}fn second() {{}}\n{filler}fn third() {{}}\n");
        assert!(original.len() > 9 * 1024 * 1024);
        std::fs::write(&path, &original).unwrap();
        let request = json!({"files":[{"path":path,"edits":[
            {"old_text":"fn first() {}","new_text":"fn first() -> u8 { 1 }"},
            {"old_text":"fn second() {}","new_text":"fn second() -> u8 { 2 }"},
            {"old_text":"fn third() {}","new_text":"fn third() -> u8 { 3 }"}
        ]}]});
        let descriptor = prepare(&request, None).unwrap();
        let outcome = execute(&request, &descriptor, &|| false).unwrap();
        assert_eq!(outcome["is_error"], false, "{outcome}");
        assert_eq!(outcome["files"][0]["status"], "committed");
        let expected = original
            .replacen("fn first() {}", "fn first() -> u8 { 1 }", 1)
            .replacen("fn second() {}", "fn second() -> u8 { 2 }", 1)
            .replacen("fn third() {}", "fn third() -> u8 { 3 }", 1);
        // Avoid printing megabytes of source when the comparison fails.
        let published = std::fs::read_to_string(&path).unwrap();
        let matches = published == expected;
        assert!(matches, "published content differs from the expected edits");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn oversized_batches_and_results_are_refused_with_the_exceeded_limit() {
        let root = crate::tests::temp_dir("batch-limit-refusal");
        let first = root.join("first");
        let second = root.join("second");
        std::fs::write(&first, "a".repeat(600)).unwrap();
        std::fs::write(&second, "b".repeat(600)).unwrap();
        let limits = SnapshotLimits {
            max_file_bytes: 1024,
            max_batch_bytes: 1100,
        };
        let unique = json!({"files":[
            {"path":first,"edits":[{"old_text":&"a".repeat(600),"new_text":"A"}]},
            {"path":second,"edits":[{"old_text":&"b".repeat(600),"new_text":"B"}]}
        ]});
        let nothing = Retain(|_, _: &str, _: &str| Value::Null);
        let descriptor = prepare(&unique, None).unwrap();
        let error = settled(execute_with_changes(
            &unique,
            &descriptor,
            limits,
            &|| false,
            &nothing,
        ))
        .unwrap_err();
        assert!(
            error.contains("file 2: file is 600 bytes, but only 499 of the 1100-byte multi-edit batch limit remain"),
            "{error}"
        );
        let growing = json!({"files":[
            {"path":first,"edits":[{"old_text":&"a".repeat(600),"new_text":"x".repeat(1100)}]}
        ]});
        let descriptor = prepare(&growing, None).unwrap();
        let error = settled(execute_with_changes(
            &growing,
            &descriptor,
            limits,
            &|| false,
            &nothing,
        ))
        .unwrap_err();
        assert!(
            error
                .contains("file 1: edited result exceeds 500 bytes, but only 500 of the 1100-byte"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "a".repeat(600));
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "b".repeat(600));
        std::fs::remove_file(first).unwrap();
        std::fs::remove_file(second).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn snapshot_limits_read_plugin_configuration() {
        assert_eq!(
            snapshot_limits(&Value::Null).unwrap(),
            SnapshotLimits::default()
        );
        assert_eq!(
            snapshot_limits(&json!({"multi_edit":{"max_file_bytes":10,"max_batch_bytes":20}}))
                .unwrap(),
            SnapshotLimits {
                max_file_bytes: 10,
                max_batch_bytes: 20
            }
        );
        assert_eq!(
            snapshot_limits(&json!({"multi_edit":{"max_file_bytes":10}}))
                .unwrap()
                .max_batch_bytes,
            SnapshotLimits::default().max_batch_bytes
        );
        assert!(snapshot_limits(&json!({"multi_edit":{"max_file_bytes":0}})).is_err());
        assert!(snapshot_limits(&json!({"multi_edit":{"unknown":1}})).is_err());
    }
}
