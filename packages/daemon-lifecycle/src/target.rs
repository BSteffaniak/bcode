//! Explicit, verified targeting for independently built daemon consumers.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use bcode_config::StateLocation;
use bcode_ipc::{ArtifactId, DaemonStatus, IpcEndpoint};
use tokio::io::AsyncReadExt as _;

/// Secret-safe failure to verify an explicit daemon target. No substitute is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DaemonTargetError {
    /// Paths or digest are invalid, inaccessible or inconsistent.
    #[error("explicit daemon executable, digest or configuration directory is invalid")]
    InvalidSelection,
    /// The selected executable did not provide a bounded supported identity response.
    #[error("selected daemon executable identity could not be verified")]
    IdentityUnavailable,
    /// Discovery is missing, ambiguous, incompatible or unavailable.
    #[error(
        "no uniquely verified running daemon matches the explicit target; start the selected Bcode artifact with the selected state and configuration"
    )]
    Unavailable,
    /// The serving daemon does not match the verified target and compatibility contract, or the
    /// verified executable has since changed or become unreadable.
    #[error(
        "serving daemon identity, state or storage compatibility does not match the explicit target"
    )]
    Incompatible,
    /// The selected executable runs its daemons under another IPC protocol version than this
    /// client speaks, so no daemon it starts can ever be reached.
    #[error("the selected Bcode speaks IPC v{daemon}; this client needs v{client}")]
    ProtocolMismatch {
        /// The protocol version the selected executable's daemons register under.
        daemon: u16,
        /// The protocol version this client speaks.
        client: u16,
    },
}

/// Verified running daemon artifact and state/configuration scope.
///
/// Construction performs identity discovery, not startup, replacement, repair or
/// session access. Discovery records are evidence only: the live handshake must match too.
/// Keeping this value does not reserve the daemon or confer session authority.
#[derive(Debug, Clone)]
pub struct DaemonTarget {
    executable: PathBuf,
    digest: String,
    location: StateLocation,
    scope: String,
    endpoint: IpcEndpoint,
    artifact: ArtifactId,
    namespace: String,
    build: String,
}

impl DaemonTarget {
    /// Verify an absolute executable against a caller-selected SHA-256 (lowercase hex) and
    /// discover its exact already-running daemon in a resolved state and configuration-directory
    /// scope.
    ///
    /// `artifact-id` is the selected executable's supported identity interface. Neither the
    /// consumer executable nor a guessed digest-to-artifact conversion is used. The trusted
    /// executable is invoked with no credentials/configuration payload and bounded output, but
    /// it inherits this process's environment, including any secrets there.
    /// Its first execution after an install includes the operating system's validation of
    /// the new file, which takes as long as it takes; callers bound the whole verification
    /// by dropping the future, which kills the probe.
    ///
    /// # Errors
    /// Rejects invalid paths/digests, changed executable bytes, unsupported identity output,
    /// incomplete/ambiguous discovery, unavailable daemons, incompatible live status and an
    /// artifact registered only under another IPC protocol version.
    pub async fn verify(
        executable: PathBuf,
        expected_sha256: String,
        location: StateLocation,
        config_directory: PathBuf,
    ) -> Result<Self, DaemonTargetError> {
        if !executable.is_absolute()
            || !config_directory.is_absolute()
            || expected_sha256.len() != 64
            || !expected_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            || !config_directory.is_dir()
        {
            return Err(DaemonTargetError::InvalidSelection);
        }
        let executable = executable
            .canonicalize()
            .map_err(|_| DaemonTargetError::InvalidSelection)?;
        if super::executable_sha256(&executable).map_err(|_| DaemonTargetError::InvalidSelection)?
            != expected_sha256
        {
            return Err(DaemonTargetError::InvalidSelection);
        }
        let artifact = if let Some(artifact) = probed_artifact(&expected_sha256) {
            artifact
        } else {
            let artifact = probe_artifact(&executable, location.root()).await?;
            if super::executable_sha256(&executable)
                .map_err(|_| DaemonTargetError::IdentityUnavailable)?
                != expected_sha256
            {
                return Err(DaemonTargetError::IdentityUnavailable);
            }
            remember_probed_artifact(&expected_sha256, &artifact);
            artifact
        };
        if let Some(daemon) = foreign_protocol(location.root(), &artifact) {
            return Err(DaemonTargetError::ProtocolMismatch {
                daemon,
                client: bcode_ipc::CURRENT_PROTOCOL_VERSION,
            });
        }
        let namespace = bcode_ipc::daemon_namespace_for(&artifact);
        let scope = bcode_config::runtime_scope_id(location.root(), &config_directory);
        let records = super::read_records_strict(location.root(), 4096)
            .map_err(|_| DaemonTargetError::Unavailable)?;
        let mut matches = records.into_iter().filter(|record| {
            record.artifact_id.as_ref() == Some(&artifact)
                && record.namespace == namespace
                && record.state_location_id.as_deref() == Some(scope.as_str())
                && record.executable_digest.as_deref() == Some(expected_sha256.as_str())
        });
        let record = matches.next().ok_or(DaemonTargetError::Unavailable)?;
        if matches.next().is_some() || record.build_fingerprint.is_empty() {
            return Err(DaemonTargetError::Unavailable);
        }
        let endpoint = record
            .endpoint
            .to_ipc_endpoint()
            .ok_or(DaemonTargetError::Unavailable)?;
        let target = Self {
            executable,
            digest: expected_sha256,
            location,
            scope,
            endpoint,
            artifact,
            namespace,
            build: record.build_fingerprint.clone(),
        };
        let status = tokio::time::timeout(Duration::from_secs(5), target.probe_status())
            .await
            .map_err(|_| DaemonTargetError::Unavailable)??;
        target.verify_status(&status)?;
        if !super::daemon_status_matches_record(&record, &status) {
            return Err(DaemonTargetError::Incompatible);
        }
        Ok(target)
    }

    /// Verified executable selected by the caller; never the consumer executable.
    #[must_use]
    pub fn executable(&self) -> &std::path::Path {
        &self.executable
    }
    /// Resolved canonical durable location.
    #[must_use]
    pub const fn state_location(&self) -> &StateLocation {
        &self.location
    }
    /// Exact artifact-scoped transport endpoint, for the client adapter.
    #[must_use]
    pub const fn endpoint(&self) -> &IpcEndpoint {
        &self.endpoint
    }
    /// Verified artifact identity, for the client handshake.
    #[must_use]
    pub const fn artifact_id(&self) -> &ArtifactId {
        &self.artifact
    }
    /// Verified namespace, for the client handshake.
    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
    /// Verified build diagnostic, for the client handshake.
    #[must_use]
    pub fn build_fingerprint(&self) -> &str {
        &self.build
    }
    /// Exact state/configuration scope, for the client handshake.
    #[must_use]
    pub fn state_scope_id(&self) -> &str {
        &self.scope
    }

    /// Recheck selected executable bytes before a connection uses this target.
    /// # Errors
    /// Rejects unavailable or replaced executable bytes without selecting a substitute.
    pub fn verify_executable(&self) -> Result<(), DaemonTargetError> {
        if super::executable_sha256(&self.executable)
            .map_err(|_| DaemonTargetError::Incompatible)?
            != self.digest
        {
            return Err(DaemonTargetError::Incompatible);
        }
        Ok(())
    }

    /// Validate every live connection against the selected artifact and current portable
    /// protocol/storage contract. A new process instance is allowed only with identical facts.
    /// # Errors
    /// Rejects mismatched or missing identities, future/older protocol and storage contracts, and
    /// changed or unreadable executable bytes.
    pub fn verify_status(&self, status: &DaemonStatus) -> Result<(), DaemonTargetError> {
        self.verify_executable()?;
        if status.namespace != self.namespace
            || status.artifact_id.as_ref() != Some(&self.artifact)
            || status.executable_digest.as_deref() != Some(self.digest.as_str())
            || status.state_location_id.as_deref() != Some(self.scope.as_str())
            || status.build_fingerprint != self.build
            || status.protocol_version != u32::from(bcode_ipc::CURRENT_PROTOCOL_VERSION)
            || status.storage_writer_epoch != Some(bcode_ipc::CURRENT_SESSION_STORAGE_WRITER_EPOCH)
            || status.session_event_schema_version
                != Some(bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION)
        {
            return Err(DaemonTargetError::Incompatible);
        }
        Ok(())
    }

    async fn probe_status(&self) -> Result<DaemonStatus, DaemonTargetError> {
        let mut stream = bcode_ipc::LocalIpcStream::connect(&self.endpoint)
            .await
            .map_err(|_| DaemonTargetError::Unavailable)?;
        let request = bcode_ipc::Request::Hello {
            client_name: "bcode-explicit-target-verification".into(),
            runtime_context: None,
            daemon_namespace: self.namespace.clone(),
            artifact_id: Some(self.artifact.clone()),
            build_fingerprint: self.build.clone(),
            state_location_id: Some(self.scope.clone()),
        };
        let envelope =
            bcode_ipc::request_envelope(1, &request).map_err(|_| DaemonTargetError::Unavailable)?;
        bcode_ipc::send_envelope(&mut stream, &envelope)
            .await
            .map_err(|_| DaemonTargetError::Unavailable)?;
        let response = bcode_ipc::recv_envelope(&mut stream)
            .await
            .map_err(|_| DaemonTargetError::Unavailable)?;
        if response.request_id != 1 || response.kind != bcode_ipc::EnvelopeKind::Response {
            return Err(DaemonTargetError::Incompatible);
        }
        match bcode_ipc::decode_response(&response.payload)
            .map_err(|_| DaemonTargetError::Unavailable)?
        {
            bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello { daemon, .. }) => Ok(daemon),
            _ => Err(DaemonTargetError::Incompatible),
        }
    }
}

/// The IPC protocol version under which daemons of `artifact` registered in `state_dir`, when
/// that is never this client's: a daemon's registry entries are named
/// `ipc-v{protocol}-{artifact}-…`, and one artifact (one build) always speaks one protocol.
/// `None` when no entry names the artifact, or one names it under this client's protocol.
fn foreign_protocol(state_dir: &std::path::Path, artifact: &ArtifactId) -> Option<u16> {
    let infix = format!("-{artifact}-");
    let mut foreign = None;
    for entry in std::fs::read_dir(state_dir.join("daemons"))
        .ok()?
        .take(4096)
    {
        let name = entry.ok()?.file_name();
        let Some(rest) = name.to_str().and_then(|name| name.strip_prefix("ipc-v")) else {
            continue;
        };
        let Some((version, tail)) = rest.split_once('-') else {
            continue;
        };
        let Ok(version) = version.parse::<u16>() else {
            continue;
        };
        if !format!("-{tail}").starts_with(&infix) {
            continue;
        }
        if version == bcode_ipc::CURRENT_PROTOCOL_VERSION {
            return None;
        }
        foreign = Some(version);
    }
    foreign
}

/// Identities executables answered for their exact bytes in this process, by SHA-256.
///
/// An executable's `artifact-id` answer is a function of its bytes alone (an embedded
/// producer identity, or a raw build's own digest), so bytes verified to have a digest
/// that was probed before answer the same again. Live handshakes still check the
/// artifact and digest the serving daemon reports.
static PROBED_ARTIFACTS: std::sync::Mutex<std::collections::BTreeMap<String, ArtifactId>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Probed identities this process remembers; more are dropped.
const PROBED_ARTIFACT_LIMIT: usize = 16;

fn probed_artifact(sha256: &str) -> Option<ArtifactId> {
    PROBED_ARTIFACTS.lock().ok()?.get(sha256).cloned()
}

fn remember_probed_artifact(sha256: &str, artifact: &ArtifactId) {
    if let Ok(mut probed) = PROBED_ARTIFACTS.lock() {
        probed.insert(sha256.to_owned(), artifact.clone());
        while probed.len() > PROBED_ARTIFACT_LIMIT {
            probed.pop_first();
        }
    }
}

/// Ask `executable` for its artifact identity. It runs with `state_root` as its state
/// directory. Where that is also this process's, it reuses the executable digest just
/// verified instead of hashing itself again.
async fn probe_artifact(
    executable: &std::path::Path,
    state_root: &std::path::Path,
) -> Result<ArtifactId, DaemonTargetError> {
    let started = std::time::Instant::now();
    let result = run_artifact_probe(executable, state_root).await;
    tracing::debug!(
        target: "bcode_daemon_lifecycle::startup",
        phase = "artifact_identity_probe",
        elapsed_us = started.elapsed().as_micros(),
        success = result.is_ok(),
        "executable identity probed"
    );
    result
}

async fn run_artifact_probe(
    executable: &std::path::Path,
    state_root: &std::path::Path,
) -> Result<ArtifactId, DaemonTargetError> {
    let mut child = tokio::process::Command::new(executable)
        .arg("artifact-id")
        .env(bcode_config::BCODE_STATE_DIR_ENV, state_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| DaemonTargetError::IdentityUnavailable)?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or(DaemonTargetError::IdentityUnavailable)?;
    // No wall-clock bound: `artifact-id` does no work beyond printing one line, so all a
    // deadline here could measure is the operating system admitting the executable. The
    // first execution of a newly installed file waits while the system validates it (on
    // macOS, tens of seconds for a large binary on a loaded machine, printing nothing),
    // which no fixed bound tells from a hang. The output stays bounded, and the caller bounds
    // the wait by dropping this future, which kills the probe.
    let mut bytes = Vec::new();
    (&mut stdout)
        .take(257)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| DaemonTargetError::IdentityUnavailable)?;
    if bytes.len() > 256 {
        return Err(DaemonTargetError::IdentityUnavailable);
    }
    let status = child
        .wait()
        .await
        .map_err(|_| DaemonTargetError::IdentityUnavailable)?;
    if !status.success() {
        return Err(DaemonTargetError::IdentityUnavailable);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| DaemonTargetError::IdentityUnavailable)?;
    let id = text
        .strip_suffix('\n')
        .ok_or(DaemonTargetError::IdentityUnavailable)?;
    if id.contains(['\r', '\n']) {
        return Err(DaemonTargetError::IdentityUnavailable);
    }
    ArtifactId::parse(id).map_err(|_| DaemonTargetError::IdentityUnavailable)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, DaemonTarget, DaemonStatus) {
        let directory = tempfile::tempdir().unwrap();
        let location = bcode_config::resolve_state_location_set(
            &bcode_config::StateConfig::default(),
            &bcode_config::StateLocationSelection {
                root: Some(directory.path().to_path_buf()),
                profile: None,
            },
        )
        .unwrap()
        .primary()
        .clone();
        let artifact = ArtifactId::parse("selected-daemon-not-consumer").unwrap();
        let executable = directory.path().join("bcode");
        std::fs::write(&executable, b"verified selected executable fixture").unwrap();
        let digest = super::super::executable_sha256(&executable).unwrap();
        let target = DaemonTarget {
            executable,
            digest,
            scope: "selected-state-config".into(),
            location,
            endpoint: IpcEndpoint::unix_socket(directory.path().join("target.sock")),
            namespace: bcode_ipc::daemon_namespace_for(&artifact),
            artifact,
            build: "selected-build".into(),
        };
        let status = DaemonStatus {
            namespace: target.namespace.clone(),
            artifact_id: Some(target.artifact.clone()),
            executable_digest: Some(target.digest.clone()),
            build_fingerprint: target.build.clone(),
            state_location_id: Some(target.scope.clone()),
            protocol_version: u32::from(bcode_ipc::CURRENT_PROTOCOL_VERSION),
            storage_writer_epoch: Some(bcode_ipc::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
            session_event_schema_version: Some(
                bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            ),
            pid: None,
            instance_id: "first".into(),
            started_at_unix_ms: 0,
        };
        (directory, target, status)
    }

    #[test]
    fn an_artifact_registered_under_another_protocol_is_a_protocol_mismatch() {
        let directory = tempfile::tempdir().unwrap();
        let daemons = directory.path().join("daemons");
        std::fs::create_dir(&daemons).unwrap();
        let artifact = ArtifactId::parse("cargo-sha256-old").unwrap();
        let old = bcode_ipc::CURRENT_PROTOCOL_VERSION - 3;
        assert_eq!(foreign_protocol(directory.path(), &artifact), None);
        // Another artifact's entries say nothing about this one.
        std::fs::write(
            daemons.join(format!("ipc-v{old}-cargo-sha256-older-scope.json")),
            b"",
        )
        .unwrap();
        assert_eq!(foreign_protocol(directory.path(), &artifact), None);
        std::fs::write(
            daemons.join(format!("ipc-v{old}-cargo-sha256-old-scope.lock")),
            b"",
        )
        .unwrap();
        assert_eq!(foreign_protocol(directory.path(), &artifact), Some(old));
        std::fs::write(
            daemons.join(format!(
                "ipc-v{}-cargo-sha256-old-scope.lock",
                bcode_ipc::CURRENT_PROTOCOL_VERSION
            )),
            b"",
        )
        .unwrap();
        assert_eq!(foreign_protocol(directory.path(), &artifact), None);
    }

    #[test]
    fn explicit_target_rejects_identity_and_compatibility_mismatches() {
        let (_directory, target, matching) = fixture();
        target.verify_status(&matching).unwrap();
        let mut cases = Vec::new();
        let mut status = matching.clone();
        status.namespace.push('x');
        cases.push(status);
        let mut status = matching.clone();
        status.artifact_id = Some(ArtifactId::current());
        cases.push(status);
        let mut status = matching.clone();
        status.executable_digest = None;
        cases.push(status);
        let mut status = matching.clone();
        status.state_location_id = Some("other-state".into());
        cases.push(status);
        let mut status = matching.clone();
        status.build_fingerprint.push('x');
        cases.push(status);
        let mut status = matching.clone();
        status.protocol_version += 1;
        cases.push(status);
        let mut status = matching.clone();
        status.storage_writer_epoch = None;
        cases.push(status);
        let mut status = matching;
        status.session_event_schema_version = None;
        cases.push(status);
        for status in cases {
            assert_eq!(
                target.verify_status(&status),
                Err(DaemonTargetError::Incompatible)
            );
        }
    }

    #[test]
    fn replacement_process_must_preserve_exact_target_not_consumer_identity() {
        let (_directory, target, mut status) = fixture();
        status.instance_id = "replacement".into();
        status.started_at_unix_ms = 42;
        target.verify_status(&status).unwrap();
        status.artifact_id = Some(ArtifactId::current());
        assert!(target.verify_status(&status).is_err());
    }

    #[test]
    fn replaced_executable_is_rejected_even_with_previously_matching_status() {
        let (_directory, target, status) = fixture();
        std::fs::write(target.executable(), b"substituted executable").unwrap();
        assert_eq!(
            target.verify_status(&status),
            Err(DaemonTargetError::Incompatible)
        );
    }

    #[test]
    fn state_and_configuration_scopes_are_independent() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let config_a = tempfile::tempdir().unwrap();
        let config_b = tempfile::tempdir().unwrap();
        let a = bcode_config::runtime_scope_id(first.path(), config_a.path());
        assert_ne!(
            a,
            bcode_config::runtime_scope_id(second.path(), config_a.path())
        );
        assert_ne!(
            a,
            bcode_config::runtime_scope_id(first.path(), config_b.path())
        );
    }

    #[tokio::test]
    async fn wrong_hash_is_rejected_before_identity_execution() {
        let (directory, target, _) = fixture();
        let result = DaemonTarget::verify(
            target.executable.clone(),
            "0".repeat(64),
            target.location,
            directory.path().to_path_buf(),
        )
        .await;
        assert!(matches!(result, Err(DaemonTargetError::InvalidSelection)));
    }

    #[tokio::test]
    async fn identity_probe_rejects_oversized_output_and_nonzero_exit() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("probe");
        for script in [
            "#!/bin/sh\nwhile :; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; done\n",
            "#!/bin/sh\nprintf 'valid-artifact\\n'; exit 1\n",
        ] {
            std::fs::write(&executable, script).unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                probe_artifact(&executable, directory.path()).await,
                Err(DaemonTargetError::IdentityUnavailable)
            );
        }
    }

    #[tokio::test]
    async fn invalid_selection_does_not_execute_or_substitute_a_target() {
        let (_directory, target, _) = fixture();
        assert!(matches!(
            DaemonTarget::verify(
                PathBuf::from("relative"),
                "a".repeat(64),
                target.location,
                PathBuf::from("/missing-config")
            )
            .await,
            Err(DaemonTargetError::InvalidSelection)
        ));
    }

    /// Answers every `Hello` on `listener` with `status`.
    async fn answer_hellos(listener: bcode_ipc::LocalIpcListener, status: DaemonStatus) {
        loop {
            let Ok(mut stream) = listener.accept().await else {
                return;
            };
            let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            assert!(matches!(
                bcode_ipc::decode_request(&envelope.payload).unwrap(),
                bcode_ipc::Request::Hello { .. }
            ));
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion::current(),
                client_id: bcode_session_models::ClientId::new(),
                daemon: status.clone(),
            });
            bcode_ipc::send_envelope(
                &mut stream,
                &bcode_ipc::response_envelope(envelope.request_id, &response).unwrap(),
            )
            .await
            .unwrap();
        }
    }

    /// A daemon record for `executable` in this process's state directory, and the listener
    /// and status of the daemon it names.
    fn registered_daemon(
        directory: &std::path::Path,
        executable: &std::path::Path,
    ) -> (
        StateLocation,
        PathBuf,
        String,
        bcode_ipc::LocalIpcListener,
        DaemonStatus,
    ) {
        use std::os::unix::fs::DirBuilderExt as _;
        let state_root = bcode_config::default_state_dir();
        let location = bcode_config::resolve_state_location_set(
            &bcode_config::StateConfig::default(),
            &bcode_config::StateLocationSelection {
                root: Some(state_root),
                profile: None,
            },
        )
        .unwrap()
        .primary()
        .clone();
        let config_directory = directory.join("config");
        std::fs::create_dir(&config_directory).unwrap();
        let artifact = ArtifactId::parse("cost-test-artifact").unwrap();
        let scope = bcode_config::runtime_scope_id(location.root(), &config_directory);
        let socket_directory = directory.join("ipc");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&socket_directory)
            .unwrap();
        let endpoint = IpcEndpoint::unix_socket(socket_directory.join("cost.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).unwrap();

        let digest = super::super::executable_sha256(executable).unwrap();
        let mut record = super::super::DaemonRecord::current_with_digest(
            &endpoint,
            directory.join("daemon.log"),
            Some(executable.to_path_buf()),
            Some(digest.clone()),
            "cost-instance".into(),
        )
        .unwrap();
        record.storage_writer_epoch = Some(bcode_ipc::CURRENT_SESSION_STORAGE_WRITER_EPOCH);
        record.artifact_id = Some(artifact.clone());
        record.namespace = bcode_ipc::daemon_namespace_for(&artifact);
        record.build_fingerprint = "cost-build".into();
        record.state_location_id = Some(scope.clone());
        super::super::write_record(location.root(), &record).unwrap();
        let status = DaemonStatus {
            namespace: record.namespace.clone(),
            protocol_version: record.protocol_version,
            artifact_id: Some(artifact),
            build_fingerprint: record.build_fingerprint.clone(),
            executable_digest: Some(digest.clone()),
            storage_writer_epoch: record.storage_writer_epoch,
            state_location_id: Some(scope),
            session_event_schema_version: Some(
                bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            ),
            pid: record.pid,
            instance_id: record.instance_id.clone(),
            started_at_unix_ms: record.started_at_unix_ms,
        };
        (location, config_directory, digest, listener, status)
    }

    /// Launch cost regression: attaching repeatedly to a running daemon hashes the selected
    /// executable once and runs its identity probe once per process, however many times the
    /// target is verified and used; changed bytes are still hashed again.
    #[tokio::test]
    async fn repeated_verification_hashes_and_probes_the_executable_once() {
        use std::os::unix::fs::PermissionsExt as _;
        const CHILD: &str = "BCODE_TARGET_COST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Digests are reused through process-wide state and the state directory, so the
            // fixture runs alone in a process whose state directory is its own.
            let state = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "target::tests::repeated_verification_hashes_and_probes_the_executable_once",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(bcode_config::BCODE_STATE_DIR_ENV, state.path())
                .status()
                .unwrap();
            assert!(
                status.success(),
                "isolated verification-cost fixture failed"
            );
            return;
        }
        let directory = tempfile::Builder::new()
            .prefix("bct-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let probes = directory.path().join("probes");
        let executable = directory.path().join("bcode");
        std::fs::write(
            &executable,
            format!(
                "#!/bin/sh\necho probe >> '{}'\nprintf 'cost-test-artifact\\n'\n",
                probes.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Digests are reused only for files whose last change is safely in the past.
        std::thread::sleep(Duration::from_millis(2_100));
        let probe_count =
            || std::fs::read_to_string(&probes).map_or(0, |text| text.lines().count());

        let (location, config_directory, digest, listener, status) =
            registered_daemon(directory.path(), &executable);
        let server = tokio::spawn(answer_hellos(listener, status.clone()));

        let verify = || {
            DaemonTarget::verify(
                executable.clone(),
                digest.clone(),
                location.clone(),
                config_directory.clone(),
            )
        };
        for _ in 0..3 {
            let target = verify().await.unwrap();
            target.verify_status(&status).unwrap();
            target.verify_executable().unwrap();
        }
        assert_eq!(probe_count(), 1, "one identity probe per process");
        assert_eq!(
            super::super::digest_cache::computed_on_this_thread(),
            1,
            "one executable hash per process"
        );

        // The same bytes written again are a change the file system reports: hashed afresh,
        // still matching, and still never probed again for an identity already answered.
        let bytes = std::fs::read(&executable).unwrap();
        std::fs::write(&executable, bytes).unwrap();
        verify().await.unwrap();
        assert!(super::super::digest_cache::computed_on_this_thread() > 1);
        assert_eq!(probe_count(), 1);
        server.abort();
    }
}
