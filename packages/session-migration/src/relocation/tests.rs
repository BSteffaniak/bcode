use super::staging::{RELOCATION_JOURNAL_FILE, RELOCATION_LOCK_FILE, read_relocation_journal};
use super::transfer::RELOCATION_BUFFER_BYTES;
use super::*;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::File;

/// Ownership probe that always reports availability.
///
/// The `Result` is structurally required to match the injected ownership-probe signature,
/// which real callers implement with a fallible lease inspection.
#[allow(
    clippy::unnecessary_wraps,
    reason = "must match the injected ownership-probe signature"
)]
fn available(
    _session_id: SessionId,
    _root: &Path,
) -> Result<SessionRelocationOwnership, Infallible> {
    Ok(SessionRelocationOwnership::Available)
}

fn seed_session(root: &Path, session_id: SessionId, bytes: &[u8]) {
    let dir = root.join(session_id.to_string());
    fs::create_dir_all(&dir).expect("session dir");
    fs::write(dir.join("session.db"), bytes).expect("session db");
}

fn fence_available<E>()
-> impl FnMut(SessionId, &mut dyn FnMut()) -> Result<SessionRelocationOwnership, E> {
    |_session_id, apply| {
        apply();
        Ok(SessionRelocationOwnership::Available)
    }
}

#[test]
fn planning_is_non_mutating_and_reports_relocatable_sessions() {
    let source = tempfile::tempdir().expect("source");
    let destination = tempfile::tempdir().expect("destination");
    let session_id = SessionId::new();
    seed_session(source.path(), session_id, b"canonical-events");

    let plan = plan_session_relocation(
        source.path(),
        destination.path(),
        &[],
        open_artifact,
        available,
    )
    .expect("plan");

    assert_eq!(plan.relocatable.len(), 1);
    assert_eq!(plan.relocatable[0].session_id, session_id);
    assert_eq!(plan.relocatable[0].canonical_bytes, 16);
    assert_eq!(
        plan.blocked,
        [] as [crate::relocation::SessionRelocationEntry; 0]
    );
    assert!(
        source.path().join(session_id.to_string()).exists(),
        "planning must not move the source"
    );
    assert!(
        !destination.path().join(session_id.to_string()).exists(),
        "planning must not create the destination"
    );
}

#[test]
fn planning_classifies_owners_conflicts_and_unreadable_sessions() {
    let source = tempfile::tempdir().expect("source");
    let destination = tempfile::tempdir().expect("destination");
    let owned = SessionId::new();
    let conflict = SessionId::new();
    let unreadable = SessionId::new();
    seed_session(source.path(), owned, b"a");
    seed_session(source.path(), conflict, b"b");
    // A canonical directory with no session.db cannot be relocated.
    fs::create_dir_all(source.path().join(unreadable.to_string())).expect("unreadable");
    seed_session(destination.path(), conflict, b"existing");

    let plan = plan_session_relocation(
        source.path(),
        destination.path(),
        &[],
        open_artifact,
        |session_id, _root| {
            if session_id == owned {
                Ok::<_, Infallible>(SessionRelocationOwnership::BlockedByOwner)
            } else {
                Ok(SessionRelocationOwnership::Available)
            }
        },
    )
    .expect("plan");

    assert_eq!(
        plan.relocatable,
        [] as [crate::relocation::SessionRelocationEntry; 0]
    );
    let blocked = plan
        .blocked
        .iter()
        .map(|entry| (entry.session_id, entry.blocked))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        blocked.get(&owned),
        Some(&Some(SessionRelocationBlock::BlockedByOwner))
    );
    assert_eq!(
        blocked.get(&conflict),
        Some(&Some(SessionRelocationBlock::DestinationConflict))
    );
    assert_eq!(
        blocked.get(&unreadable),
        Some(&Some(SessionRelocationBlock::Unreadable))
    );
}

#[test]
fn relocation_moves_canonical_bytes_and_removes_the_source() {
    let source = tempfile::tempdir().expect("source");
    let destination = tempfile::tempdir().expect("destination");
    let session_id = SessionId::new();
    seed_session(source.path(), session_id, b"canonical-events");

    let plan = plan_session_relocation(
        source.path(),
        destination.path(),
        &[],
        open_artifact,
        available,
    )
    .expect("plan");
    let report = relocate_sessions::<Infallible, _>(
        source.path(),
        destination.path(),
        &plan,
        open_artifact,
        fence_available(),
    )
    .expect("relocate");

    assert_eq!(report.relocated, vec![session_id]);
    assert_eq!(
        fs::read(
            destination
                .path()
                .join(session_id.to_string())
                .join("session.db")
        )
        .expect("destination bytes"),
        b"canonical-events",
        "canonical bytes must survive relocation unchanged"
    );
    assert!(
        !source.path().join(session_id.to_string()).exists(),
        "a completed relocation is a move, not a copy"
    );
}

#[test]
fn relocation_never_leaves_a_staging_directory_or_journal_behind() {
    let source = tempfile::tempdir().expect("source");
    let destination = tempfile::tempdir().expect("destination");
    let session_id = SessionId::new();
    seed_session(source.path(), session_id, b"canonical");

    let plan = plan_session_relocation(
        source.path(),
        destination.path(),
        &[],
        open_artifact,
        available,
    )
    .expect("plan");
    relocate_sessions::<Infallible, _>(
        source.path(),
        destination.path(),
        &plan,
        open_artifact,
        fence_available(),
    )
    .expect("relocate");

    assert!(
        !destination
            .path()
            .join(format!("relocating-{session_id}"))
            .exists(),
        "staging must be published, not retained"
    );
    assert!(
        !destination
            .path()
            .join(session_id.to_string())
            .join(RELOCATION_JOURNAL_FILE)
            .exists(),
        "canonical storage must not carry a relocation journal"
    );
    assert!(
        !destination
            .path()
            .join(session_id.to_string())
            .join(RELOCATION_LOCK_FILE)
            .exists(),
        "canonical storage must not carry a relocation lock file"
    );
}

#[test]
fn a_live_owner_blocks_relocation_and_leaves_the_source_authoritative() {
    let source = tempfile::tempdir().expect("source");
    let destination = tempfile::tempdir().expect("destination");
    let session_id = SessionId::new();
    seed_session(source.path(), session_id, b"canonical");

    // Plan while unowned, then apply under a fence that refuses: the fence is the
    // authority, so nothing may move even though the plan said relocatable.
    let plan = plan_session_relocation(
        source.path(),
        destination.path(),
        &[],
        open_artifact,
        available,
    )
    .expect("plan");
    let report = relocate_sessions::<Infallible, _>(
        source.path(),
        destination.path(),
        &plan,
        open_artifact,
        |_session_id, _apply| Ok(SessionRelocationOwnership::BlockedByOwner),
    )
    .expect("relocate");

    assert_eq!(report.relocated, [] as [bcode_session_models::SessionId; 0]);
    assert_eq!(
        report.blocked.first().and_then(|entry| entry.blocked),
        Some(SessionRelocationBlock::BlockedByOwner)
    );
    assert!(
        source.path().join(session_id.to_string()).exists(),
        "a refused relocation must leave the source authoritative"
    );
    assert!(!destination.path().join(session_id.to_string()).exists());
}

#[test]
fn a_destination_conflict_is_never_merged_or_overwritten() {
    let source = tempfile::tempdir().expect("source");
    let destination = tempfile::tempdir().expect("destination");
    let session_id = SessionId::new();
    seed_session(source.path(), session_id, b"source-history");
    seed_session(destination.path(), session_id, b"destination-history");

    let plan = plan_session_relocation(
        source.path(),
        destination.path(),
        &[],
        open_artifact,
        available,
    )
    .expect("plan");
    assert!(plan.relocatable.is_empty(), "a conflict is not relocatable");

    // Even if a stale plan claims it is relocatable, application re-checks under the fence.
    let forced = SessionRelocationPlan {
        relocatable: vec![SessionRelocationEntry {
            session_id,
            canonical_bytes: 0,
            has_pinned_artifacts: false,
            blocked: None,
            detail: None,
        }],
        blocked: Vec::new(),
    };
    relocate_sessions::<Infallible, _>(
        source.path(),
        destination.path(),
        &forced,
        open_artifact,
        fence_available(),
    )
    .expect("relocate");

    assert_eq!(
        fs::read(
            destination
                .path()
                .join(session_id.to_string())
                .join("session.db")
        )
        .expect("destination bytes"),
        b"destination-history",
        "an existing canonical destination must never be overwritten"
    );
    assert!(
        source.path().join(session_id.to_string()).exists(),
        "the source must survive a refused conflict"
    );
}

#[test]
fn pinned_artifacts_are_copied_to_the_destination_and_retained_at_the_source() {
    let source = tempfile::tempdir().expect("source");
    let destination = tempfile::tempdir().expect("destination");
    let session_id = SessionId::new();
    seed_session(source.path(), session_id, b"canonical");
    let artifacts = session_artifact_dir(source.path(), session_id);
    fs::create_dir_all(&artifacts).expect("artifacts");
    fs::write(artifacts.join("run.bcsr"), b"recording-bytes").expect("artifact");

    let plan = plan_session_relocation(
        source.path(),
        destination.path(),
        &[],
        open_artifact,
        available,
    )
    .expect("plan");
    assert!(plan.relocatable[0].has_pinned_artifacts);
    assert_eq!(plan.pinned_artifact_sessions(), vec![session_id]);

    let report = relocate_sessions::<Infallible, _>(
        source.path(),
        destination.path(),
        &plan,
        open_artifact,
        fence_available(),
    )
    .expect("relocate");

    assert_eq!(report.retained_pinned_artifacts, vec![session_id]);
    assert_eq!(
        fs::read(session_artifact_dir(destination.path(), session_id).join("run.bcsr"))
            .expect("destination artifact"),
        b"recording-bytes",
        "the relocated session must resolve artifacts at its new root"
    );
    assert_eq!(
        fs::read(artifacts.join("run.bcsr")).expect("source artifact"),
        b"recording-bytes",
        "absolute URIs already in canonical history must stay resolvable at the source"
    );
}

#[test]
fn relocation_refuses_identical_source_and_destination_roots() {
    let root = tempfile::tempdir().expect("root");
    let error = plan_session_relocation(root.path(), root.path(), &[], open_artifact, available)
        .expect_err("identical roots must be refused");
    assert!(matches!(error, SessionRelocationError::SameLocation { .. }));
}

#[test]
fn abandoned_staging_is_inventoried_then_pruned_without_touching_canonical_sessions() {
    let destination = tempfile::tempdir().expect("destination");
    let session_id = SessionId::new();
    let staging = destination.path().join(format!("relocating-{session_id}"));
    fs::create_dir_all(&staging).expect("staging");
    fs::write(staging.join("session.db"), b"partial").expect("partial copy");
    let canonical = SessionId::new();
    seed_session(destination.path(), canonical, b"untouched");

    // Inventory first: reporting must not mutate anything.
    let inventory = prune_relocation_staging(destination.path(), false).expect("inventory");
    assert_eq!(inventory.prunable.len(), 1);
    assert_eq!(inventory.prunable[0].session_id, session_id);
    assert_eq!(inventory.prunable[0].staged_bytes, 7);
    assert!(inventory.pruned.is_empty(), "inventory must not delete");
    assert!(staging.exists(), "inventory must not mutate staging");

    let report = prune_relocation_staging(destination.path(), true).expect("prune");

    assert_eq!(report.pruned, vec![session_id]);
    assert!(!staging.exists(), "abandoned staging must be pruned");
    assert!(
        destination.path().join(canonical.to_string()).exists(),
        "canonical sessions must never be pruned as staging"
    );
}

/// A staging directory whose advisory lock is still held belongs to a running relocation and
/// must never be pruned, even with `apply`.
#[test]
fn live_staging_is_reported_rather_than_pruned() {
    let destination = tempfile::tempdir().expect("destination");
    let session_id = SessionId::new();
    let staging = destination.path().join(format!("relocating-{session_id}"));
    fs::create_dir_all(&staging).expect("staging");
    let lock_path = staging.join(RELOCATION_LOCK_FILE);
    let held = File::create(&lock_path).expect("lock file");
    held.lock().expect("hold the lock like a live relocation");

    let report = prune_relocation_staging(destination.path(), true).expect("prune");

    assert!(
        report.prunable.is_empty(),
        "a live relocation is not prunable"
    );
    assert_eq!(report.live.len(), 1);
    assert_eq!(report.live[0].session_id, session_id);
    assert!(report.live[0].live);
    assert_eq!(report.pruned, [] as [bcode_session_models::SessionId; 0]);
    assert!(
        staging.exists(),
        "pruning must never delete a running relocation's staging directory"
    );

    // Once the owner releases the lock, the same directory becomes prunable.
    drop(held);
    let after = prune_relocation_staging(destination.path(), true).expect("prune");
    assert_eq!(after.pruned, vec![session_id]);
    assert!(!staging.exists());
}

#[test]
fn derived_state_and_coordination_state_are_not_carried_across() {
    let source = tempfile::tempdir().expect("source");
    let destination = tempfile::tempdir().expect("destination");
    let session_id = SessionId::new();
    seed_session(source.path(), session_id, b"canonical");
    // Per-root coordination and derived state live outside the session directory.
    fs::create_dir_all(source.path().join("leases").join(session_id.to_string())).expect("leases");
    fs::create_dir_all(source.path().join("locks")).expect("locks");
    fs::write(source.path().join("catalog.db"), b"derived-catalog").expect("catalog");

    let plan = plan_session_relocation(
        source.path(),
        destination.path(),
        &[],
        open_artifact,
        available,
    )
    .expect("plan");
    relocate_sessions::<Infallible, _>(
        source.path(),
        destination.path(),
        &plan,
        open_artifact,
        fence_available(),
    )
    .expect("relocate");

    assert!(
        !destination.path().join("leases").exists(),
        "leases are per-root coordination state and must not be copied"
    );
    assert!(
        !destination.path().join("locks").exists(),
        "locks are per-root coordination state and must not be copied"
    );
    assert!(
        !destination.path().join("catalog.db").exists(),
        "derived catalogs are rebuilt at the destination, not migrated"
    );
}

#[test]
fn selecting_explicit_sessions_plans_only_those_sessions() {
    let source = tempfile::tempdir().expect("source");
    let destination = tempfile::tempdir().expect("destination");
    let wanted = SessionId::new();
    let other = SessionId::new();
    seed_session(source.path(), wanted, b"a");
    seed_session(source.path(), other, b"b");

    let plan = plan_session_relocation(
        source.path(),
        destination.path(),
        &[wanted],
        open_artifact,
        available,
    )
    .expect("plan");

    assert_eq!(plan.relocatable.len(), 1);
    assert_eq!(plan.relocatable[0].session_id, wanted);
}

/// Stands in for the session runtime's compressed containers: one payload with a marker.
fn open_artifact(path: &Path) -> std::io::Result<Option<Box<dyn Read>>> {
    if path.is_dir() {
        let payload = path.join("payload");
        if !payload.exists() {
            return Ok(None);
        }
        let stored = fs::read(payload)?;
        let content = stored
            .strip_prefix(b"packed:")
            .ok_or(ErrorKind::InvalidData)?
            .to_vec();
        return Ok(Some(Box::new(std::io::Cursor::new(content))));
    }
    Ok(Some(Box::new(File::open(path)?)))
}

/// Store an artifact the way compression does: a container in the place of the file.
fn pack(path: &Path) {
    let content = fs::read(path).expect("read");
    fs::remove_file(path).expect("remove");
    write(&path.join("payload"), &[b"packed:", &content[..]].concat());
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("mode");
}

/// Modes of `root` and everything below it, by relative path.
#[cfg(unix)]
fn modes(root: &Path) -> BTreeMap<PathBuf, u32> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut paths = vec![PathBuf::new()];
    paths.extend(files(root).expect("tree").into_keys());
    paths
        .into_iter()
        .map(|path| {
            let metadata = fs::symlink_metadata(root.join(&path)).expect("metadata");
            (path, metadata.permissions().mode() & 0o7777)
        })
        .collect()
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().expect("parent")).expect("parent");
    fs::write(path, bytes).expect("write");
}

/// File contents by path relative to `root`, or `None` when it does not exist.
fn files(root: &Path) -> Option<BTreeMap<PathBuf, Vec<u8>>> {
    fn collect(root: &Path, directory: &Path, found: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(directory).expect("read dir") {
            let path = entry.expect("entry").path();
            let relative = path.strip_prefix(root).expect("relative").to_path_buf();
            if path.is_dir() {
                found.insert(relative, Vec::new());
                collect(root, &path, found);
            } else {
                found.insert(relative, fs::read(&path).expect("read"));
            }
        }
    }
    root.exists().then(|| {
        let mut found = BTreeMap::new();
        collect(root, root, &mut found);
        found
    })
}

/// Two locations, and one session with every shape of content that a move must preserve.
struct Locations {
    _temp: tempfile::TempDir,
    source: PathBuf,
    destination: PathBuf,
    session_id: SessionId,
    session: BTreeMap<PathBuf, Vec<u8>>,
    artifacts: BTreeMap<PathBuf, Vec<u8>>,
    #[cfg(unix)]
    session_modes: BTreeMap<PathBuf, u32>,
}

impl Locations {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let session_id = SessionId::new();
        let session = source.join(session_id.to_string());
        write(
            &session.join("session.db"),
            &vec![0x5a; RELOCATION_BUFFER_BYTES * 2 + 7],
        );
        write(&session.join("nested/manifest.json"), b"{}");
        // Names that relocation uses for itself are ordinary session content here.
        write(&session.join("relocation.lock"), b"session content");
        fs::create_dir(session.join("empty")).expect("empty directory");
        let artifacts = session_artifact_dir(&source, session_id);
        write(&artifacts.join("run.bcsr"), b"recording-bytes");
        write(&artifacts.join("pages/one.html"), b"page");
        fs::create_dir(artifacts.join("empty")).expect("empty directory");
        // Modes that no umask produces by itself.
        #[cfg(unix)]
        for (path, mode) in [
            (session.clone(), 0o710),
            (session.join("nested"), 0o751),
            (session.join("session.db"), 0o640),
            (artifacts.clone(), 0o750),
            (artifacts.join("pages"), 0o711),
            (artifacts.join("empty"), 0o555),
            (artifacts.join("run.bcsr"), 0o440),
        ] {
            set_mode(&path, mode);
        }
        Self {
            #[cfg(unix)]
            session_modes: modes(&session),
            session: files(&session).expect("session"),
            artifacts: files(&artifacts).expect("artifacts"),
            _temp: temp,
            source,
            destination,
            session_id,
        }
    }

    fn session_dir(&self, root: &Path) -> PathBuf {
        root.join(self.session_id.to_string())
    }

    fn plan(&self) -> SessionRelocationPlan {
        plan_session_relocation(
            &self.source,
            &self.destination,
            &[],
            open_artifact,
            available,
        )
        .expect("plan")
    }

    fn apply(&self, plan: &SessionRelocationPlan, method: MoveMethod) -> SessionRelocationReport {
        relocate_sessions_by::<Infallible, _>(
            &self.source,
            &self.destination,
            plan,
            open_artifact,
            fence_available(),
            method,
        )
        .expect("relocate")
    }

    fn is_complete(&self, root: &Path) -> bool {
        files(&self.session_dir(root)).as_ref() == Some(&self.session)
            && files(&session_artifact_dir(root, self.session_id)).as_ref() == Some(&self.artifacts)
    }

    #[track_caller]
    fn assert_moved(&self) {
        assert!(self.is_complete(&self.destination));
        assert!(!self.session_dir(&self.source).exists());
        assert_eq!(
            files(&session_artifact_dir(&self.source, self.session_id)).as_ref(),
            Some(&self.artifacts),
            "recorded absolute URIs must stay resolvable at the source"
        );
        #[cfg(unix)]
        {
            assert_eq!(
                modes(&self.session_dir(&self.destination)),
                self.session_modes
            );
            assert_eq!(
                modes(&session_artifact_dir(&self.destination, self.session_id)),
                modes(&session_artifact_dir(&self.source, self.session_id)),
                "every directory must get its mode, also from an interrupted move"
            );
        }
        for root in [&self.source, &self.destination] {
            assert!(
                !staging_path(root, self.session_id).exists(),
                "staging must not be left in {}",
                root.display()
            );
        }
    }
}

const METHODS: [MoveMethod; 2] = [MoveMethod::RenameOnOneDisk, MoveMethod::Copy];

#[test]
fn a_move_preserves_every_file_and_directory() {
    for method in METHODS {
        let locations = Locations::new();
        let report = locations.apply(&locations.plan(), method);
        assert_eq!(report.relocated, [locations.session_id]);
        assert_eq!(report.retained_pinned_artifacts, [locations.session_id]);
        assert!(report.blocked.is_empty() && report.failed.is_empty());
        locations.assert_moved();
    }
}

#[cfg(unix)]
#[test]
fn a_move_preserves_permissions_and_modification_times() {
    use std::os::unix::fs::PermissionsExt as _;
    for method in METHODS {
        let locations = Locations::new();
        let session = locations.session_dir(&locations.source);
        fs::set_permissions(&session, fs::Permissions::from_mode(0o700)).expect("mode");
        fs::set_permissions(
            session.join("session.db"),
            fs::Permissions::from_mode(0o600),
        )
        .expect("mode");
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        fs::File::options()
            .write(true)
            .open(session.join("session.db"))
            .and_then(|file| file.set_modified(modified))
            .expect("modified");

        locations.apply(&locations.plan(), method);

        let moved = locations.session_dir(&locations.destination);
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(&moved), 0o700);
        assert_eq!(mode(&moved.join("session.db")), 0o600);
        assert_eq!(
            fs::metadata(moved.join("session.db"))
                .and_then(|metadata| metadata.modified())
                .expect("modified"),
            modified
        );
    }
}

#[cfg(unix)]
#[test]
fn on_one_disk_the_session_directory_itself_is_renamed() {
    let locations = Locations::new();
    let id = |root: &Path| recorded_file_id(&locations.session_dir(root)).expect("file id");
    let before = id(&locations.source);
    locations.apply(&locations.plan(), MoveMethod::RenameOnOneDisk);
    assert_eq!(id(&locations.destination), before);
}

#[test]
fn a_session_with_a_directory_database_is_relocated() {
    for method in METHODS {
        let locations = Locations::new();
        let id = SessionId::new();
        let session = locations.source.join(id.to_string());
        write(&session.join("session.db/format"), b"BCODE_SESSION_DB 1\n");
        write(&session.join("session.db/data.db"), b"data");
        let report = locations.apply(&locations.plan(), method);
        assert_eq!(report.relocated.len(), 2);
        assert_eq!(
            fs::read(
                locations
                    .destination
                    .join(id.to_string())
                    .join("session.db/data.db")
            )
            .expect("moved"),
            b"data"
        );
    }
}

/// A move back finds the artifacts that the first move left behind.
#[test]
fn a_session_can_move_back_with_new_and_extended_artifacts() {
    for method in METHODS {
        let mut locations = Locations::new();
        locations.apply(&locations.plan(), method);
        std::mem::swap(&mut locations.source, &mut locations.destination);

        let artifacts = session_artifact_dir(&locations.source, locations.session_id);
        #[cfg(unix)]
        set_mode(&artifacts.join("run.bcsr"), 0o640);
        write(&artifacts.join("run.bcsr"), b"recording-bytes, continued");
        write(&artifacts.join("new/late.txt"), b"late");
        locations.artifacts = files(&artifacts).expect("artifacts");

        let report = locations.apply(&locations.plan(), method);
        assert_eq!(report.relocated, [locations.session_id]);
        locations.assert_moved();
    }
}

#[cfg(unix)]
#[test]
fn moved_artifacts_are_files_of_their_own() {
    use std::os::unix::fs::MetadataExt as _;
    for method in METHODS {
        let locations = Locations::new();
        locations.apply(&locations.plan(), method);
        let document = Path::new("pages/one.html");
        let [source, destination] = [&locations.source, &locations.destination]
            .map(|root| session_artifact_dir(root, locations.session_id));
        for path in locations.artifacts.keys() {
            for root in [&source, &destination] {
                let metadata = fs::metadata(root.join(path)).expect("metadata");
                assert!(metadata.is_dir() || metadata.nlink() == 1, "{path:?}");
            }
        }
        // A write in place reaches only the copy it was made to.
        fs::write(destination.join(document), b"edited").expect("edit");
        assert_eq!(fs::read(source.join(document)).expect("old"), b"page");
    }
}

/// The session was used after its first move, so the leftovers differ in every possible way.
#[test]
fn differing_leftovers_are_kept_under_another_name_when_moving_back() {
    for method in METHODS {
        let mut locations = Locations::new();
        write(
            &session_artifact_dir(&locations.source, locations.session_id).join("turns/a"),
            b"was a directory",
        );
        locations.apply(&locations.plan(), method);
        std::mem::swap(&mut locations.source, &mut locations.destination);
        let leftovers = session_artifact_dir(&locations.destination, locations.session_id);
        // An earlier kept name must not be reused.
        write(&leftovers.join("pages/one.html.kept-1"), b"kept before");

        let artifacts = session_artifact_dir(&locations.source, locations.session_id);
        write(&artifacts.join("pages/one.html"), b"PAGE, ticked");
        fs::remove_dir_all(artifacts.join("turns")).expect("remove");
        write(&artifacts.join("turns"), b"is a file");
        write(
            &artifacts.join("pages/one.html.kept-2"),
            b"the source has this name",
        );

        let plan = locations.plan();
        let detail = plan.relocatable[0].detail.as_ref().expect("detail");
        assert!(detail.contains("pages/one.html.kept-3"), "{detail}");
        assert!(detail.contains("turns.kept-1"), "{detail}");
        let report = locations.apply(&plan, method);

        assert_eq!(report.relocated, [locations.session_id]);
        assert_eq!(
            report.kept_artifacts,
            [
                leftovers.join("pages/one.html.kept-3"),
                leftovers.join("turns.kept-1")
            ]
        );
        for (path, content) in [
            ("pages/one.html", &b"PAGE, ticked"[..]),
            ("pages/one.html.kept-1", b"kept before"),
            ("pages/one.html.kept-2", b"the source has this name"),
            ("pages/one.html.kept-3", b"page"),
            ("turns", b"is a file"),
            ("turns.kept-1/a", b"was a directory"),
        ] {
            assert_eq!(fs::read(leftovers.join(path)).expect(path), content);
        }
    }
}

#[test]
fn raw_and_compressed_forms_of_one_artifact_are_equal() {
    for method in METHODS {
        for pack_source in [true, false] {
            let mut locations = Locations::new();
            locations.apply(&locations.plan(), method);
            std::mem::swap(&mut locations.source, &mut locations.destination);
            let [source, destination] = [&locations.source, &locations.destination]
                .map(|root| session_artifact_dir(root, locations.session_id));
            pack(&if pack_source { &source } else { &destination }.join("run.bcsr"));

            let plan = locations.plan();
            assert_eq!(plan.relocatable[0].detail, None);
            let report = locations.apply(&plan, method);

            assert_eq!(report.relocated, [locations.session_id]);
            assert_eq!(report.kept_artifacts, [] as [PathBuf; 0]);
            let mut content = Vec::new();
            open_artifact(&destination.join("run.bcsr"))
                .expect("open")
                .expect("artifact")
                .read_to_end(&mut content)
                .expect("read");
            assert_eq!(content, b"recording-bytes");
        }
    }
}

#[test]
fn compressed_artifacts_move_whole_and_replace_different_or_damaged_ones() {
    for method in METHODS {
        for leftover in [&b"packed:something else"[..], b"damaged"] {
            let locations = Locations::new();
            let artifact = Path::new("pages/one.html");
            pack(&session_artifact_dir(&locations.source, locations.session_id).join(artifact));
            let destination = session_artifact_dir(&locations.destination, locations.session_id);
            write(&destination.join(artifact).join("payload"), leftover);

            let report = locations.apply(&locations.plan(), method);

            assert_eq!(report.relocated, [locations.session_id]);
            assert_eq!(
                fs::read(destination.join(artifact).join("payload")).expect("moved"),
                b"packed:page"
            );
            assert_eq!(
                fs::read(destination.join("pages/one.html.kept-1/payload")).expect("kept"),
                leftover
            );
        }
    }
}

#[test]
fn a_crash_while_leftovers_are_set_aside_loses_neither_version() {
    for method in METHODS {
        for phase in ["one_artifact_set_aside", "one_artifact_published"] {
            let locations = Locations::new();
            let leftovers = session_artifact_dir(&locations.destination, locations.session_id);
            write(&leftovers.join("pages/one.html"), b"older page");
            run_crash_child(&locations, method, phase);

            let report = locations.apply(&locations.plan(), method);

            assert_eq!(report.relocated, [locations.session_id]);
            assert_eq!(
                fs::read(leftovers.join("pages/one.html")).expect("new"),
                b"page"
            );
            assert_eq!(
                fs::read(leftovers.join("pages/one.html.kept-1")).expect("old"),
                b"older page"
            );
            assert!(!leftovers.join("pages/one.html.kept-2").exists());
        }
    }
}

/// With a session at the destination, its artifacts belong to it.
#[test]
fn a_different_artifact_of_a_session_at_the_destination_is_a_planned_conflict() {
    let locations = Locations::new();
    run_crash_child(&locations, MoveMethod::Copy, "before_source_unlink");
    prune_without_journal(&locations);
    let artifacts = session_artifact_dir(&locations.destination, locations.session_id);
    write(&artifacts.join("pages/one.html"), b"something else");

    let plan = locations.plan();

    assert_eq!(plan.relocatable, [] as [SessionRelocationEntry; 0]);
    assert_eq!(
        plan.blocked[0].blocked,
        Some(SessionRelocationBlock::DestinationConflict)
    );
    let detail = plan.blocked[0].detail.as_ref().expect("detail");
    assert!(detail.contains("one.html"), "{detail}");
    assert_eq!(
        fs::read(artifacts.join("pages/one.html")).expect("kept"),
        b"something else"
    );
    assert!(locations.is_complete(&locations.source));
}

/// Leave the session in both places without the journal, as an older build did.
fn prune_without_journal(locations: &Locations) {
    fs::remove_dir_all(staging_path(&locations.destination, locations.session_id))
        .expect("remove staging");
}

#[cfg(unix)]
#[test]
fn links_and_special_files_stop_the_move_of_that_session_only() {
    use std::os::unix::{fs::symlink, net::UnixListener};
    type Plant = fn(&Path);
    let plants: [Plant; 3] = [
        |path| symlink("session.db", path).expect("link"),
        |path| symlink("/nowhere", path).expect("dangling link"),
        |path| drop(UnixListener::bind(path).expect("socket")),
    ];
    for method in METHODS {
        for plant in plants {
            for in_artifacts in [false, true] {
                let locations = Locations::new();
                let ordinary = SessionId::new();
                seed_session(&locations.source, ordinary, b"ordinary");
                // A plan made before the file appeared must not let it be dropped either.
                let stale = locations.plan();
                let directory = if in_artifacts {
                    session_artifact_dir(&locations.source, locations.session_id)
                } else {
                    locations.session_dir(&locations.source)
                };
                let unusual = directory.join("odd");
                plant(&unusual);

                let plan = locations.plan();
                let report = locations.apply(&stale, method);

                assert_eq!(report.relocated, [ordinary]);
                for blocked in [&plan.blocked, &report.blocked] {
                    assert_eq!(blocked.len(), 1);
                    assert_eq!(blocked[0].session_id, locations.session_id);
                    assert_eq!(
                        blocked[0].blocked,
                        Some(SessionRelocationBlock::UnsupportedFile)
                    );
                    assert!(blocked[0].detail.as_ref().expect("detail").contains("odd"));
                }
                fs::symlink_metadata(&unusual).expect("the unusual file must be kept");
                assert!(!locations.session_dir(&locations.destination).exists());
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn a_linked_session_directory_is_reported() {
    let locations = Locations::new();
    let elsewhere = locations.source.with_file_name("elsewhere");
    fs::rename(locations.session_dir(&locations.source), &elsewhere).expect("move away");
    std::os::unix::fs::symlink(&elsewhere, locations.session_dir(&locations.source)).expect("link");
    let plan = locations.plan();
    assert_eq!(plan.relocatable, [] as [SessionRelocationEntry; 0]);
    assert_eq!(
        plan.blocked[0].blocked,
        Some(SessionRelocationBlock::UnsupportedFile)
    );
}

#[test]
fn a_session_that_appears_at_the_destination_is_not_reported_as_relocated() {
    for method in METHODS {
        let locations = Locations::new();
        let plan = locations.plan();
        seed_session(
            &locations.destination,
            locations.session_id,
            b"other history",
        );

        let report = locations.apply(&plan, method);

        assert_eq!(report.relocated, [] as [SessionId; 0]);
        assert_eq!(report.retained_pinned_artifacts, [] as [SessionId; 0]);
        assert_eq!(
            report.blocked[0].blocked,
            Some(SessionRelocationBlock::DestinationConflict)
        );
        assert!(locations.is_complete(&locations.source));
        assert_eq!(
            fs::read(
                locations
                    .session_dir(&locations.destination)
                    .join("session.db")
            )
            .expect("destination"),
            b"other history"
        );
    }
}

#[cfg(unix)]
#[test]
fn one_failed_session_is_reported_and_does_not_hide_the_others() {
    let locations = Locations::new();
    let ordinary = SessionId::new();
    seed_session(&locations.source, ordinary, b"ordinary");
    let plan = locations.plan();
    // A file where the staging directory belongs makes this one session fail.
    write(
        &staging_path(&locations.destination, locations.session_id),
        b"in the way",
    );
    let report = locations.apply(&plan, MoveMethod::Copy);
    assert_eq!(report.relocated, [ordinary]);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].session_id, locations.session_id);
    assert!(locations.is_complete(&locations.source));
}

#[test]
fn a_fence_error_fails_only_that_session() {
    let locations = Locations::new();
    let ordinary = SessionId::new();
    seed_session(&locations.source, ordinary, b"ordinary");
    let report = relocate_sessions(
        &locations.source,
        &locations.destination,
        &locations.plan(),
        open_artifact,
        |session_id, apply| {
            if session_id == locations.session_id {
                return Err("lock file is unreadable");
            }
            apply();
            Ok(SessionRelocationOwnership::Available)
        },
    )
    .expect("relocate");
    assert_eq!(report.relocated, [ordinary]);
    assert!(report.failed[0].error.contains("lock file is unreadable"));
    assert!(locations.is_complete(&locations.source));
}

#[test]
fn a_held_staging_directory_is_neither_moved_into_nor_pruned() {
    let locations = Locations::new();
    fs::create_dir_all(&locations.destination).expect("destination");
    let claim = StagingClaim::acquire(&locations.destination, locations.session_id, false)
        .expect("acquire")
        .expect("free");
    write(
        &claim.session().join("session.db"),
        b"another process is writing",
    );

    let report = locations.apply(&locations.plan(), MoveMethod::Copy);
    assert_eq!(
        report.blocked[0].blocked,
        Some(SessionRelocationBlock::InProgress)
    );
    assert!(locations.is_complete(&locations.source));

    for apply in [false, true] {
        let report = prune_relocation_staging(&locations.destination, apply).expect("prune");
        assert_eq!(report.live.len(), 1);
        assert!(report.prunable.is_empty() && report.pruned.is_empty());
    }
    assert!(claim.session().join("session.db").exists());

    drop(claim);
    let report = locations.apply(&locations.plan(), MoveMethod::Copy);
    assert_eq!(report.relocated, [locations.session_id]);
    locations.assert_moved();
}

/// Claims race with removal, which is where a lock inside the directory it protects can go wrong.
#[test]
fn only_one_claim_holds_a_staging_directory_at_a_time() {
    let root = tempfile::tempdir().expect("root");
    let session_id = SessionId::new();
    let holders = std::sync::atomic::AtomicUsize::new(0);
    let claimed = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                use std::sync::atomic::Ordering::SeqCst;
                for _ in 0..200 {
                    let Some(claim) =
                        StagingClaim::acquire(root.path(), session_id, false).expect("acquire")
                    else {
                        continue;
                    };
                    assert_eq!(holders.fetch_add(1, SeqCst), 0, "two holders at once");
                    write(&claim.session().join("session.db"), b"mine");
                    std::thread::yield_now();
                    assert!(claim.session().join("session.db").exists());
                    holders.fetch_sub(1, SeqCst);
                    claimed.fetch_add(1, SeqCst);
                    claim.remove().expect("remove");
                }
            });
        }
    });
    assert!(claimed.into_inner() > 0);
}

#[test]
fn concurrent_moves_of_one_session_end_with_one_complete_copy() {
    for method in METHODS {
        let locations = Locations::new();
        let plan = locations.plan();
        let reports = std::thread::scope(|scope| {
            let moves = [(); 3].map(|()| scope.spawn(|| locations.apply(&plan, method)));
            moves.map(|moved| moved.join().expect("move"))
        });
        let relocated = reports
            .iter()
            .filter(|report| !report.relocated.is_empty())
            .count();
        assert_eq!(relocated, 1, "{reports:?}");
        locations.assert_moved();
    }
}

fn journal(locations: &Locations) -> SessionRelocationJournal {
    SessionRelocationJournal {
        schema_version: SESSION_RELOCATION_JOURNAL_SCHEMA_VERSION,
        session_id: locations.session_id,
        source_root: locations.source.clone(),
        destination_root: locations.destination.clone(),
        stage: SessionRelocationStage::Copying,
        published_file_id: None,
        source_digest: None,
    }
}

#[test]
fn a_staging_journal_records_interrupted_progress() {
    let locations = Locations::new();
    fs::create_dir_all(&locations.destination).expect("destination");
    let claim = StagingClaim::acquire(&locations.destination, locations.session_id, false)
        .expect("acquire")
        .expect("free");
    let staging = staging_path(&locations.destination, locations.session_id);
    let mut expected = journal(&locations);
    claim.write_journal(&expected).expect("journal");
    assert_eq!(
        read_relocation_journal(&staging).expect("read").as_ref(),
        Some(&expected)
    );
    expected.stage = SessionRelocationStage::Verified;
    claim.write_journal(&expected).expect("journal");
    assert_eq!(
        read_relocation_journal(&staging).expect("read"),
        Some(expected)
    );
}

#[test]
fn an_unknown_future_journal_version_is_surfaced_and_kept() {
    let locations = Locations::new();
    let staging = staging_path(&locations.destination, locations.session_id);
    let mut future = serde_json::to_value(journal(&locations)).expect("encode");
    future["schema_version"] = (SESSION_RELOCATION_JOURNAL_SCHEMA_VERSION + 1).into();
    future["stage"] = "an unknown stage".into();
    write(
        &staging.join(RELOCATION_JOURNAL_FILE),
        future.to_string().as_bytes(),
    );

    let error = read_relocation_journal(&staging)
        .expect_err("a newer journal schema must not be interpreted as a known older form");
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    let plan = locations.plan();
    assert_eq!(plan.relocatable, [] as [SessionRelocationEntry; 0]);
    assert!(
        plan.blocked[0]
            .detail
            .as_ref()
            .expect("detail")
            .contains("newer")
    );
    let report = prune_relocation_staging(&locations.destination, true).expect("prune");
    assert_eq!(report.unfinished.len(), 1);
    assert!(staging.join(RELOCATION_JOURNAL_FILE).exists());
    assert!(locations.is_complete(&locations.source));
}

/// Older builds published the session first and could stop while copying its artifacts.
#[test]
fn a_move_interrupted_by_an_older_build_is_finished() {
    let locations = Locations::new();
    let source = locations.session_dir(&locations.source);
    let destination = locations.session_dir(&locations.destination);
    fs::create_dir_all(&destination).expect("destination");
    for path in locations.session.keys() {
        if source.join(path).is_dir() {
            fs::create_dir_all(destination.join(path)).expect("directory");
        } else {
            fs::copy(source.join(path), destination.join(path)).expect("copy");
        }
    }
    let artifacts = session_artifact_dir(&locations.destination, locations.session_id);
    write(&artifacts.join("run.bcsr"), b"recording");

    let report = locations.apply(&locations.plan(), MoveMethod::Copy);
    assert_eq!(report.relocated, [locations.session_id]);
    locations.assert_moved();
}

fn run_crash_child(locations: &Locations, method: MoveMethod, phase: &str) {
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "relocation::tests::crash_helper", "--ignored"])
        .env("BCODE_SESSION_RELOCATION_CRASH_SOURCE", &locations.source)
        .env(
            "BCODE_SESSION_RELOCATION_CRASH_DESTINATION",
            &locations.destination,
        )
        .env(
            "BCODE_SESSION_RELOCATION_CRASH_COPY",
            if method == MoveMethod::Copy { "1" } else { "0" },
        )
        .env("BCODE_SESSION_RELOCATION_CRASH_PHASE", phase)
        .output()
        .expect("run crash child");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        assert!(
            output.status.signal().is_some(),
            "{method:?} must reach {phase}: {output:?}"
        );
    }
    assert!(!output.status.success());
}

#[test]
#[ignore = "subprocess helper for the crash tests"]
fn crash_helper() {
    let variable = |name: &str| std::env::var_os(name).expect("crash test variable");
    let source = PathBuf::from(variable("BCODE_SESSION_RELOCATION_CRASH_SOURCE"));
    let destination = PathBuf::from(variable("BCODE_SESSION_RELOCATION_CRASH_DESTINATION"));
    let method = if variable("BCODE_SESSION_RELOCATION_CRASH_COPY") == "1" {
        MoveMethod::Copy
    } else {
        MoveMethod::RenameOnOneDisk
    };
    let plan = plan_session_relocation(&source, &destination, &[], open_artifact, available)
        .expect("plan");
    relocate_sessions_by::<Infallible, _>(
        &source,
        &destination,
        &plan,
        open_artifact,
        fence_available(),
        method,
    )
    .expect("relocate");
}

/// Every step of a move, in order.
fn crash_phases(method: MoveMethod) -> &'static [&'static str] {
    match method {
        MoveMethod::Copy => &[
            "staging_claimed",
            "artifacts_staged",
            "during_copy",
            "before_verification",
            "session_staged",
            "before_publish",
            "one_directory_created",
            "one_artifact_published",
            "artifacts_published",
            "before_source_unlink",
            "source_retired",
            "source_removed",
        ],
        MoveMethod::RenameOnOneDisk => &[
            "staging_claimed",
            "artifacts_staged",
            "before_publish",
            "one_directory_created",
            "one_artifact_published",
            "artifacts_published",
            "source_renamed",
        ],
    }
}

/// A process that stops after any step leaves one complete copy, never shows a partial session,
/// and the same command finishes the move.
#[test]
fn a_crash_after_any_step_keeps_a_complete_copy_and_can_be_finished() {
    for method in METHODS {
        for phase in crash_phases(method) {
            let locations = Locations::new();
            run_crash_child(&locations, method, phase);

            assert!(
                locations.is_complete(&locations.source)
                    || locations.is_complete(&locations.destination),
                "{method:?} {phase}: no complete copy"
            );
            for root in [&locations.source, &locations.destination] {
                assert!(
                    !locations.session_dir(root).exists() || locations.is_complete(root),
                    "{method:?} {phase}: a partial session is visible"
                );
            }
            let staging = prune_relocation_staging(&locations.destination, false).expect("list");
            assert!(staging.live.is_empty(), "a dead process is not live");

            let report = locations.apply(&locations.plan(), method);
            assert_eq!(
                report.relocated,
                [locations.session_id],
                "{method:?} {phase}: {report:?}"
            );
            locations.assert_moved();
        }
    }
}

/// Pruning between the crash and the next run may discard staging, but no session data.
#[test]
fn pruning_after_a_crash_never_prevents_finishing() {
    for method in METHODS {
        for phase in crash_phases(method) {
            let locations = Locations::new();
            run_crash_child(&locations, method, phase);
            for root in [&locations.source, &locations.destination] {
                prune_relocation_staging(root, true).expect("prune");
            }
            locations.apply(&locations.plan(), method);
            locations.assert_moved();
        }
    }
}

#[test]
fn a_published_session_that_was_used_since_the_crash_keeps_its_changes() {
    let mut locations = Locations::new();
    run_crash_child(&locations, MoveMethod::Copy, "before_source_unlink");
    let database = locations
        .session_dir(&locations.destination)
        .join("session.db");
    write(&database, b"continued at the destination");
    locations.session.insert(
        PathBuf::from("session.db"),
        b"continued at the destination".to_vec(),
    );

    let report = locations.apply(&locations.plan(), MoveMethod::Copy);
    assert_eq!(report.relocated, [locations.session_id]);
    locations.assert_moved();
}

#[test]
fn a_source_that_changed_after_the_crash_is_a_conflict() {
    let locations = Locations::new();
    run_crash_child(&locations, MoveMethod::Copy, "before_source_unlink");
    write(
        &locations.session_dir(&locations.source).join("session.db"),
        b"continued at the source",
    );
    let plan = locations.plan();
    assert_eq!(plan.relocatable, [] as [SessionRelocationEntry; 0]);
    assert_eq!(
        plan.blocked[0].blocked,
        Some(SessionRelocationBlock::DestinationConflict)
    );
}
