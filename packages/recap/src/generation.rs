//! Durable, private generation checkpoints. Completed model calls are never silently repeated.
use crate::{
    engine::GenerateRequest,
    model::{
        AnalysisFuture, AnalysisRequest, AnalysisResponse, ModelError, ModelExecutor, ModelFuture,
        ModelRequest, ModelResponse,
    },
    model_configuration::ResumeModelConfiguration,
    process::Cancellation,
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Errors preserve existing checkpoints and never imply provider work had no effects.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Another owner still holds the operation lock.
    #[error("generation is already running")]
    Busy,
    /// Unknown, damaged, conflicting or unsafe durable state.
    #[error("generation checkpoint requires attention: {0}")]
    Invalid(&'static str),
    /// What the saved work depends on is not what it was. Holds a phrase like "its model".
    #[error(
        "generation cannot be resumed: {0} changed since it was saved; restore that to resume it, or start a new generation"
    )]
    Changed(String),
    /// The model identity is not the saved one, and nothing tells what differs.
    #[error(
        "generation cannot be resumed: its model selection or settings are not the saved ones, and which of them differ was not recorded. An older version may have saved it; then it may not be resumable even with unchanged settings, and needs a new generation"
    )]
    Unrecorded,
    /// Storage could not be read or committed.
    #[error("generation checkpoint I/O failed")]
    Io(#[from] std::io::Error),
    /// A typed checkpoint could not be decoded.
    #[error("generation checkpoint decoding failed")]
    Json(#[from] serde_json::Error),
}
type Result<T> = std::result::Result<T, Error>;
const MAX_RECORD: u64 = 64 * 1024 * 1024;

/// Independently validated operation kind in the generation compatibility envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub enum Kind {
    /// New document generation.
    Create,
    /// Next revision of an existing document.
    Refine,
}

/// Caller-visible recovery facts, without prompts, credentials, or raw errors.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    /// Typed operation identity; not inferred from source titles or paths.
    pub kind: Kind,
    /// Compatibility boundary; future versions are rejected without modifying them.
    pub version: u32,
    /// Retained creation or refinement request; explicit generation persistence owns its
    /// source content.
    pub request: GenerateRequest,
    /// Explicit replay namespace owned by the model adapter.
    pub executor: Option<String>,
    /// Immutable source/media policy fingerprint.
    pub preparation: String,
    /// Exact published document revision, once committed. `None` does not prove that nothing
    /// was committed, because saving this marker can fail.
    pub published: Option<u64>,
}

/// A process-exclusive generation lease. OS locks release on process death.
pub struct Journal {
    root: PathBuf,
    _lease: File,
    /// Immutable operation header.
    pub status: Status,
    retry_uncertain: bool,
    writes: Mutex<()>,
}

/// Hash a normalized serialized value without persisting request-only credentials.
pub(crate) fn digest(value: &impl Serialize) -> Result<String> {
    Ok(Sha256::digest(serde_json::to_vec(value)?)
        .iter()
        .fold(String::new(), |mut text, byte| {
            use std::fmt::Write as _;
            write!(&mut text, "{byte:02x}").expect("writing to String");
            text
        }))
}
/// Produce a non-secret replay identity from adapter-owned normalized selection facts.
#[must_use]
pub fn identity(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .fold(String::new(), |mut text, byte| {
            use std::fmt::Write as _;
            write!(&mut text, "{byte:02x}").expect("writing to String");
            text
        })
}
/// Fingerprints of the parts of a model selection by name.
type Parts = std::collections::BTreeMap<String, String>;
/// File of a generation that holds the [`Parts`] of its model identity.
const PARTS: &str = "identity.json";
/// Append named fingerprints to an identity, as [`ModelExecutor::recovery_identity`] allows.
#[must_use]
pub fn identity_with_parts(identity: &str, parts: &Parts) -> String {
    let mut text = identity.to_owned();
    for (name, fingerprint) in parts {
        text.extend([";", name, "=", fingerprint]);
    }
    text
}
fn split_identity(identity: &str) -> (&str, Parts) {
    let (selection, parts) = identity.split_once(';').unwrap_or((identity, ""));
    let parts = parts
        .split(';')
        .filter_map(|part| part.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    (selection, parts)
}
/// Name what differs between two values of [`ModelExecutor::recovery_identity`], if they are not
/// of the same selection. The names are empty if the values do not tell.
#[must_use]
pub fn changed_selection(saved: &str, current: &str) -> Option<Vec<String>> {
    let ((saved, before), (current, now)) = (split_identity(saved), split_identity(current));
    (saved != current).then(|| {
        now.into_iter()
            .filter(|(name, value)| before.get(name).is_some_and(|saved| saved != value))
            .map(|(name, _)| name)
            .collect()
    })
}
/// What to name when only a resume with other options explains that the identities differ.
const RESUMED_WITH: &str = "the model options that it was last resumed with";
/// Name what differs between the settings saved in `root` and those of `model`, given that their
/// identities differ in `names`. Returns `names` if the settings do not tell more.
fn changed_model(
    root: &Path,
    model: Option<&dyn ModelExecutor>,
    names: Vec<String>,
) -> Vec<String> {
    let Some(model) = model else {
        return names;
    };
    let saved = record::<ResumeModelConfiguration>(root, "model.json");
    let (Ok(Some(saved)), Some(current)) = (saved, model.resume_configuration()) else {
        return names;
    };
    let mut changed = Vec::from_iter(model.changed_configuration(&saved));
    let (before, now) = (&saved.options, &current.options);
    if before.timeout != now.timeout {
        changed.push("timeout".to_owned());
    }
    if before.max_output_tokens != now.max_output_tokens {
        changed.push("output token limit".to_owned());
    }
    if before.config_path != now.config_path {
        changed.push("choice of model configuration file".to_owned());
    }
    if !changed.is_empty() {
        return changed;
    }
    // The identity covers the whole file and how its path was written, but the saved settings only
    // what the model depends on. They are also replaced when a resume overrides them, and the
    // identity is not.
    if names.is_empty() && before == now {
        changed.push(if now.config_path.as_os_str().is_empty() {
            RESUMED_WITH.to_owned()
        } else {
            format!("model configuration file, or how its path was written, or {RESUMED_WITH},")
        });
        return changed;
    }
    names
}
fn refusal(changed: &[String]) -> Error {
    let changed = changed.join(" and ");
    Error::Changed(if changed == RESUMED_WITH {
        changed
    } else {
        format!("its {changed}")
    })
}
/// Name the generation that refines `document` into `revision`.
#[must_use]
pub fn refinement_id(document: &str, revision: u64) -> String {
    format!("{document}-r{revision}")
}
/// Name an attempt to refine `document` into `revision`, counted from one.
///
/// The first is the [`refinement_id`]. Further ones have a suffix with a dot, which no document ID
/// contains.
#[must_use]
pub fn refinement_attempt_id(document: &str, revision: u64, attempt: u32) -> String {
    let first = refinement_id(document, revision);
    if attempt <= 1 {
        first
    } else {
        format!("{first}.{attempt}")
    }
}
/// Whether `id` can name a generation: a document ID, or one extended by
/// [`refinement_attempt_id`], which can therefore be longer than a document ID.
#[must_use]
pub fn is_generation_id(id: &str) -> bool {
    let valid = |id| crate::contracts::validate_id(id).is_ok();
    valid(id)
        || id.rsplit_once("-r").is_some_and(|(document, revision)| {
            let (revision, attempt) = revision.split_once('.').unwrap_or((revision, "1"));
            valid(document)
                && revision.parse::<u64>().is_ok_and(|revision| {
                    attempt.parse::<u32>().is_ok_and(|attempt| {
                        refinement_attempt_id(document, revision, attempt) == id
                    })
                })
        })
}
fn directory(path: &Path) -> Result<PathBuf> {
    match bcode_confined_fs::create_private_dir(path) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error.into()),
        _ => {}
    }
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(Error::Invalid("unsafe checkpoint directory"));
    }
    Ok(path.canonicalize()?)
}
#[derive(Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    checksum: String,
    value: serde_json::Value,
}
fn record<T: DeserializeOwned>(root: &Path, name: &str) -> Result<Option<T>> {
    let path = root.join(name);
    let metadata = match path.symlink_metadata() {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > MAX_RECORD {
        return Err(Error::Invalid("unsafe or oversized checkpoint"));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_RECORD + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err(Error::Invalid("oversized checkpoint"));
    }
    let envelope: Envelope = serde_json::from_slice(&bytes)?;
    if envelope.version != 1 || digest(&envelope.value)? != envelope.checksum {
        return Err(Error::Invalid("unsupported or damaged checkpoint record"));
    }
    Ok(Some(serde_json::from_value(envelope.value)?))
}
fn atomic(root: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let value = serde_json::to_value(value)?;
    let envelope = Envelope {
        version: 1,
        checksum: digest(&value)?,
        value,
    };
    let bytes = serde_json::to_vec(&envelope)?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err(Error::Invalid("oversized checkpoint"));
    }
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    bcode_confined_fs::persist(file, &root.join(name))?;
    bcode_confined_fs::sync_directory_path(root)?;
    Ok(())
}
impl Journal {
    /// Open an explicit generation, retaining ownership until this value is dropped.
    /// # Errors
    /// Rejects unsafe paths, concurrent ownership, changed requests/selection, and unknown versions.
    pub fn open(
        root: &Path,
        request: &GenerateRequest,
        executor: Option<String>,
        preparation: String,
        retry_uncertain: bool,
    ) -> Result<Self> {
        Self::open_kind(
            root,
            request,
            executor,
            preparation,
            retry_uncertain,
            Kind::Create,
            None,
        )
    }
    /// Like [`Self::open`]. `model` only explains a refusal, from the settings saved for it.
    pub(crate) fn open_kind(
        root: &Path,
        request: &GenerateRequest,
        executor: Option<String>,
        preparation: String,
        retry_uncertain: bool,
        kind: Kind,
        model: Option<&dyn ModelExecutor>,
    ) -> Result<Self> {
        let valid = match kind {
            Kind::Create => crate::contracts::validate_id(&request.id).is_ok(),
            Kind::Refine => is_generation_id(&request.id),
        };
        if !valid {
            return Err(Error::Invalid("invalid generation ID"));
        }
        fs::create_dir_all(root)?;
        let store = directory(root)?;
        let generations = directory(&store.join("generations"))?;
        let root = directory(&generations.join(&request.id))?;
        let lease_path = root.join("owner");
        if lease_path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(Error::Invalid("symlink generation lease"));
        }
        let lease = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lease_path)?;
        lease.try_lock().map_err(|_| Error::Busy)?;
        let (executor, parts) = executor.map_or((None, Parts::new()), |identity| {
            let (selection, parts) = split_identity(&identity);
            (Some(selection.to_owned()), parts)
        });
        // Only explains refusals, so that a damaged record does not matter.
        let saved_parts = record::<Parts>(&root, PARTS).ok().flatten();
        let status = if let Some(status) = record::<Status>(&root, "status.json")? {
            if status.version != 1 {
                return Err(Error::Invalid(
                    "it was saved by a newer version of recap; resume it with that version",
                ));
            }
            let Some(saved) = &status.executor else {
                return Err(Error::Invalid("adapter has no stable recovery identity"));
            };
            let Some(current) = &executor else {
                return Err(Error::Invalid(
                    "the current model selection cannot be identified; check its configuration",
                ));
            };
            if status.kind != kind {
                return Err(Error::Invalid("generation operation kind changed"));
            }
            let mut changed = Vec::new();
            if digest(&status.request)? != digest(request)? {
                changed.push("request".to_owned());
            }
            if status.preparation != preparation {
                changed.push("source policy".to_owned());
            }
            let names = changed_selection(
                &identity_with_parts(saved, &saved_parts.clone().unwrap_or_default()),
                &identity_with_parts(current, &parts),
            );
            if let Some(names) = names {
                let names = changed_model(&root, model, names);
                if names.is_empty() && changed.is_empty() {
                    return Err(Error::Unrecorded);
                }
                if names.is_empty() {
                    changed.push("model selection or settings".to_owned());
                }
                changed.extend(names);
            }
            if !changed.is_empty() {
                return Err(refusal(&changed));
            }
            status
        } else {
            let status = Status {
                kind,
                version: 1,
                request: request.clone(),
                executor,
                preparation,
                published: None,
            };
            atomic(&root, "status.json", &status)?;
            status
        };
        // Beside the header, whose form other versions check strictly.
        if !parts.is_empty() && saved_parts.as_ref() != Some(&parts) {
            let _ = atomic(&root, PARTS, &parts);
        }
        directory(&root.join("calls"))?;
        directory(&root.join("assets"))?;
        // Derived discovery pointer failure must not prevent explicit-ID recovery.
        let _ = atomic(&generations, "latest.json", &request.id);
        Ok(Self {
            root,
            _lease: lease,
            status,
            retry_uncertain,
            writes: Mutex::new(()),
        })
    }
    /// Give a refinement of `current` its ID, and tell whether that generation is a new one.
    ///
    /// The newest attempt saved with the same request, policy, model and base continues, unless
    /// `restart` is set. Any other attempt, also one that cannot be read, stays under its own ID,
    /// and `request` gets the first free one.
    /// # Errors
    /// Rejects unsafe paths, and any attempt that still runs.
    pub(crate) fn assign_refinement_id(
        store: &Path,
        request: &mut GenerateRequest,
        current: &crate::contracts::RecapDocument,
        executor: &dyn ModelExecutor,
        preparation: &str,
        restart: bool,
    ) -> Result<bool> {
        let identity = executor.recovery_identity();
        let identity = identity
            .as_deref()
            .map(|identity| split_identity(identity).0);
        let revision = current.revision.saturating_add(1);
        let mut newest = None;
        let mut attempt = 1;
        loop {
            request.id = refinement_attempt_id(&request.source_id, revision, attempt);
            let root = store.join("generations").join(&request.id);
            if root
                .symlink_metadata()
                .is_ok_and(|metadata| !metadata.is_dir())
            {
                return Err(Error::Invalid("unsafe checkpoint directory"));
            }
            let status = match record::<Status>(&root, "status.json") {
                Ok(None) => break,
                Ok(Some(status)) => Some(status).filter(|status| status.version == 1),
                // Damaged, or saved by a newer version.
                Err(Error::Json(_) | Error::Invalid(_)) => None,
                Err(error) => return Err(error),
            };
            if let Some(status) = status.filter(|status| status.kind == Kind::Refine) {
                let lease = OpenOptions::new().write(true).open(root.join("owner"))?;
                lease.try_lock().map_err(|_| Error::Busy)?;
                if !restart
                    && identity.is_some()
                    && status.executor.as_deref() == identity
                    && status.preparation == preparation
                    && digest(&status.request)? == digest(request)?
                    && Self::keeps_settings(&root, executor)?
                    && Self::refines(&root, current)?
                {
                    newest = Some(attempt);
                }
            }
            attempt = attempt
                .checked_add(1)
                .ok_or(Error::Invalid("too many refinement attempts"))?;
        }
        if let Some(newest) = newest {
            request.id = refinement_attempt_id(&request.source_id, revision, newest);
        }
        Ok(newest.is_none())
    }
    /// Whether the attempt in `root` started from `current`, or has not saved where it starts.
    /// Another document may have had the same ID and revision.
    fn refines(root: &Path, current: &crate::contracts::RecapDocument) -> Result<bool> {
        match record::<crate::contracts::RecapDocument>(root, "previous.json") {
            Ok(previous) => Ok(previous.is_none_or(|previous| previous == *current)),
            Err(Error::Json(_) | Error::Invalid(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// Whether `executor` uses the model settings saved in `root`, if any are.
    fn keeps_settings(root: &Path, executor: &dyn ModelExecutor) -> Result<bool> {
        match record(root, "model.json") {
            Ok(saved) => {
                Ok(saved.is_none_or(|saved| executor.changed_configuration(&saved).is_none()))
            }
            Err(Error::Json(_) | Error::Invalid(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// Refuse to continue with other model settings than the saved ones.
    pub(crate) fn check_model_configuration(&self, executor: &dyn ModelExecutor) -> Result<()> {
        self.read("model.json")?
            .and_then(|saved| executor.changed_configuration(&saved))
            .map_or(Ok(()), |changed| {
                Err(Error::Changed(format!("its {changed}")))
            })
    }
    /// The most recently opened generation, if it is an unfinished refinement of `document`.
    #[must_use]
    pub fn unfinished_refinement(
        store: &Path,
        document: &crate::contracts::RecapDocument,
    ) -> Option<String> {
        let id = Self::latest(store).ok()?;
        let status = Self::inspect(store, &id).ok()?;
        let next = refinement_id(&document.id, document.revision.saturating_add(1));
        let refines_next = id
            .strip_prefix(&next)
            .is_some_and(|attempt| attempt.is_empty() || attempt.starts_with('.'));
        (status.kind == Kind::Refine
            && status.request.source_id == document.id
            && status.published.is_none()
            && refines_next)
            .then_some(id)
    }

    /// Read the most recently opened generation identity without executing or repairing anything.
    /// # Errors
    /// Rejects missing or invalid derived pointers; it does not substitute another generation.
    pub fn latest(store: &Path) -> Result<String> {
        let root = store.canonicalize()?.join("generations");
        if root.symlink_metadata()?.file_type().is_symlink() {
            return Err(Error::Invalid("unsafe generation root"));
        }
        let id =
            record::<String>(&root, "latest.json")?.ok_or(Error::Invalid("no saved generation"))?;
        Self::inspect(store, &id)?;
        Ok(id)
    }

    /// Restore a saved source/media policy, without acquiring execution authority.
    /// # Errors
    /// Rejects missing, unsupported or changed configuration records.
    pub fn configuration(store: &Path, id: &str) -> Result<crate::engine::EngineOptions> {
        let status = Self::inspect(store, id)?;
        let unreadable = || {
            Error::Invalid(
                "another version of recap saved its source policy, which this one cannot restore; start a new generation",
            )
        };
        let options = record::<crate::engine::EngineOptions>(
            &store.join("generations").join(id),
            "configuration.json",
        )
        .map_err(|error| match error {
            Error::Json(_) => unreadable(),
            error => error,
        })?
        .ok_or(Error::Invalid("missing generation configuration"))?;
        if digest(&format!("recap-engine-v2:{options:?}"))? != status.preparation {
            return Err(unreadable());
        }
        Ok(options)
    }

    /// Read a bounded, exact generation header without claiming execution ownership.
    /// # Errors
    /// Rejects missing, damaged and future headers or unsafe roots.
    pub fn inspect(store: &Path, id: &str) -> Result<Status> {
        if !is_generation_id(id) {
            return Err(Error::Invalid("invalid generation ID"));
        }
        if store.symlink_metadata()?.file_type().is_symlink() {
            return Err(Error::Invalid("unsafe store root"));
        }
        let root = store.canonicalize()?;
        let generations = root.join("generations");
        if generations.symlink_metadata()?.file_type().is_symlink() {
            return Err(Error::Invalid("unsafe generation root"));
        }
        let directory = generations.join(id);
        if directory.canonicalize()? != directory
            || directory.symlink_metadata()?.file_type().is_symlink()
        {
            return Err(Error::Invalid("unsafe generation path"));
        }
        let status = record::<Status>(&directory, "status.json")?
            .ok_or(Error::Invalid("generation not found"))?;
        if status.version != 1 || status.request.id != id {
            return Err(Error::Invalid("unsupported or conflicting checkpoint"));
        }
        Ok(status)
    }
    /// Read saved model references without resolving providers or acquiring execution ownership.
    /// # Errors
    /// Rejects unsupported, damaged, unsafe or differently bound settings.
    pub fn model_configuration(store: &Path, id: &str) -> Result<Option<ResumeModelConfiguration>> {
        let status = Self::inspect(store, id)?;
        let directory = directory(&store.join("generations").join(id))?;
        let saved: Option<ResumeModelConfiguration> = record(&directory, "model.json")?;
        if let Some(saved) = &saved {
            Self::validate_model_configuration(&status, saved)?;
        }
        Ok(saved)
    }
    fn validate_model_configuration(
        status: &Status,
        saved: &ResumeModelConfiguration,
    ) -> Result<()> {
        if saved.version != 1 || status.executor.as_ref() != Some(&saved.identity) {
            return Err(Error::Invalid(
                "unsupported or conflicting saved model configuration",
            ));
        }
        Ok(())
    }
    pub(crate) fn save_model_configuration(
        &self,
        saved: Option<ResumeModelConfiguration>,
    ) -> Result<()> {
        if let Some(saved) = saved {
            Self::validate_model_configuration(&self.status, &saved)?;
            self.write("model.json", &saved)?;
        }
        Ok(())
    }
    pub(crate) fn read<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        record(&self.root, name)
    }
    pub(crate) fn write(&self, name: &str, value: &impl Serialize) -> Result<()> {
        atomic(&self.root, name, value)
    }
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
    /// Mark publication only after the authoritative document commit.
    /// # Errors
    /// Returns an error if the marker cannot be written; this does not roll back a committed
    /// document.
    pub fn published(&self, revision: u64) -> Result<()> {
        let mut status = self.status.clone();
        status.published = Some(revision);
        self.write("status.json", &status)
    }
    fn begin<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let _guard = self
            .writes
            .lock()
            .map_err(|_| Error::Invalid("checkpoint lock poisoned"))?;
        let root = self.root.join("calls");
        if root.symlink_metadata()?.file_type().is_symlink() {
            return Err(Error::Invalid("unsafe calls directory"));
        }
        if let Some(result) = record(&root, &format!("{key}.done"))? {
            return Ok(Some(result));
        }
        let inflight = format!("{key}.started");
        if record::<u32>(&root, &inflight)?.is_some() && !self.retry_uncertain {
            return Err(Error::Invalid(
                "unresolved model call; explicit retry approval required",
            ));
        }
        atomic(&root, &inflight, &1_u32)?;
        Ok(None)
    }
    fn finish(&self, key: &str, value: &impl Serialize) -> Result<()> {
        let root = self.root.join("calls");
        atomic(&root, &format!("{key}.done"), value)
    }
}

/// Memoizes exact completed calls inside one generation; never retries errors itself.
pub(crate) struct Executor<'a> {
    pub inner: &'a dyn ModelExecutor,
    pub journal: &'a Journal,
}
impl ModelExecutor for Executor<'_> {
    fn recovery_identity(&self) -> Option<String> {
        self.inner.recovery_identity()
    }
    fn resume_configuration(&self) -> Option<ResumeModelConfiguration> {
        self.inner.resume_configuration()
    }
    fn changed_configuration(&self, saved: &ResumeModelConfiguration) -> Option<String> {
        self.inner.changed_configuration(saved)
    }
    fn execute<'a>(&'a self, request: ModelRequest, cancel: &'a Cancellation) -> ModelFuture<'a> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let key = digest(&request).map_err(|_| ModelError::Checkpoint)?;
            if let Some(response) = self
                .journal
                .begin::<ModelResponse>(&key)
                .map_err(|_| ModelError::RecoveryRequired)?
            {
                cancel.activity(crate::activity::Activity::Reused);
                return Ok(response);
            }
            let response = self.inner.execute(request, cancel).await?;
            self.journal
                .finish(&key, &response)
                .map_err(|_| ModelError::Checkpoint)?;
            Ok(response)
        })
    }
    fn execute_analysis<'a>(
        &'a self,
        request: AnalysisRequest,
        cancel: &'a Cancellation,
    ) -> AnalysisFuture<'a> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let key = digest(&request).map_err(|_| ModelError::Checkpoint)?;
            if let Some(response) = self
                .journal
                .begin::<AnalysisResponse>(&key)
                .map_err(|_| ModelError::RecoveryRequired)?
            {
                cancel.activity(crate::activity::Activity::Reused);
                return Ok(response);
            }
            let response = self.inner.execute_analysis(request, cancel).await?;
            self.journal
                .finish(&key, &response)
                .map_err(|_| ModelError::Checkpoint)?;
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        sync::atomic::{AtomicUsize, Ordering},
    };
    fn request() -> GenerateRequest {
        GenerateRequest {
            id: "recovery-test".into(),
            source_id: "source".into(),
            source_title: "Source".into(),
            input: crate::source::SourceInput::Youtube(
                "https://www.youtube.com/watch?v=lXUZvyajciY".into(),
            ),
            transcript: None,
            intent: crate::contracts::GenerationIntent::default(),
        }
    }
    #[test]
    fn resume_model_configuration_is_optional_versioned_and_bound_to_original_identity() {
        use crate::model_configuration::{ModelConfiguration, ResumeModelConfiguration};
        let root = tempfile::tempdir().unwrap();
        let journal = open(root.path(), false);
        assert!(
            Journal::model_configuration(root.path(), "recovery-test")
                .unwrap()
                .is_none()
        );
        let saved = ResumeModelConfiguration {
            version: 1,
            identity: "offline-model-v1".into(),
            selection_fingerprint: "selection".into(),
            config_fingerprint: Some("fingerprint".into()),
            options: ModelConfiguration {
                config_path: "/private/config.toml".into(),
                profile: Some("original".into()),
                context: None,
                model: Some("model".into()),
                provider: Some("provider".into()),
                endpoint: None,
                auth_profile: Some("account-reference".into()),
                max_output_tokens: 10000,
                timeout: std::time::Duration::from_secs(300),
            },
        };
        journal
            .save_model_configuration(Some(saved.clone()))
            .unwrap();
        drop(journal);
        assert_eq!(
            Journal::model_configuration(root.path(), "recovery-test").unwrap(),
            Some(saved.clone())
        );
        let journal = open(root.path(), false);
        let mut invalid = saved.clone();
        invalid.identity = "other".into();
        assert!(journal.save_model_configuration(Some(invalid)).is_err());
        let mut future = saved;
        future.version = 2;
        journal.write("model.json", &future).unwrap();
        assert!(Journal::model_configuration(root.path(), "recovery-test").is_err());
    }

    fn open(root: &Path, approve: bool) -> Journal {
        Journal::open(
            root,
            &request(),
            Some("offline-model-v1".into()),
            "policy".into(),
            approve,
        )
        .unwrap()
    }
    fn call() -> ModelRequest {
        ModelRequest {
            instructions: "trusted".into(),
            input_text: "source".into(),
            images: vec![],
            max_response_bytes: 4096,
        }
    }
    struct Model {
        calls: AtomicUsize,
        fail: bool,
    }
    impl ModelExecutor for Model {
        fn execute<'a>(&'a self, _: ModelRequest, _: &'a Cancellation) -> ModelFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.fail {
                    Err(ModelError::ExecutionFailed)
                } else {
                    Ok(ModelResponse {
                        title: "accepted result".into(),
                        sections: vec![],
                        image_choices: BTreeMap::new(),
                    })
                }
            })
        }
    }
    #[tokio::test]
    async fn reopened_completed_call_is_reused_but_uncertain_call_requires_approval() {
        let directory = tempfile::tempdir().unwrap();
        let model = Model {
            calls: AtomicUsize::new(0),
            fail: false,
        };
        let journal = open(directory.path(), false);
        let first = Executor {
            inner: &model,
            journal: &journal,
        }
        .execute(call(), &Cancellation::default())
        .await
        .unwrap();
        drop(journal);
        let journal = open(directory.path(), false);
        assert_eq!(
            Executor {
                inner: &model,
                journal: &journal
            }
            .execute(call(), &Cancellation::default())
            .await
            .unwrap(),
            first
        );
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        let failing = Model {
            calls: AtomicUsize::new(0),
            fail: true,
        };
        let mut changed = call();
        changed.input_text = "new work".into();
        assert!(
            Executor {
                inner: &failing,
                journal: &journal
            }
            .execute(changed.clone(), &Cancellation::default())
            .await
            .is_err()
        );
        drop(journal);
        let journal = open(directory.path(), false);
        assert!(matches!(
            Executor {
                inner: &model,
                journal: &journal
            }
            .execute(changed.clone(), &Cancellation::default())
            .await,
            Err(ModelError::RecoveryRequired)
        ));
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        drop(journal);
        let journal = open(directory.path(), true);
        Executor {
            inner: &model,
            journal: &journal,
        }
        .execute(changed, &Cancellation::default())
        .await
        .unwrap();
        assert_eq!(model.calls.load(Ordering::SeqCst), 2);
    }
    #[test]
    fn generation_ids_cover_every_refinement_without_widening_document_ids() {
        let longest = "x".repeat(128);
        for id in [
            longest.clone(),
            refinement_id(&longest, 2),
            refinement_id(&longest, u64::MAX),
            refinement_id("a-r2", 3),
            refinement_attempt_id(&longest, 2, 2),
        ] {
            assert!(is_generation_id(&id), "{id}");
        }
        for id in [
            "x".repeat(129),
            format!("{longest}-r"),
            format!("{longest}-r+2"),
            format!("{longest}-r02"),
            format!("{longest}-r2.1"),
            format!("{longest}-r2.02"),
            "a.2".to_owned(),
            refinement_id("../escape", 2),
        ] {
            assert!(!is_generation_id(&id), "{id}");
        }
        let directory = tempfile::tempdir().unwrap();
        let mut request = request();
        request.id = refinement_id(&longest, 2);
        let identity = Some("offline-model-v1".to_owned());
        let open = |kind| {
            Journal::open_kind(
                directory.path(),
                &request,
                identity.clone(),
                "policy".into(),
                false,
                kind,
                None,
            )
        };
        assert!(open(Kind::Create).is_err(), "a document ID stays bounded");
        drop(open(Kind::Refine).unwrap());
        assert!(Journal::inspect(directory.path(), &request.id).is_ok());
    }
    #[test]
    fn a_refusal_names_what_changed_since_the_generation_was_saved() {
        let saved = "one;account rules=a;model=m;provider=p";
        assert_eq!(changed_selection(saved, saved), None);
        // Saved before identities had parts, or with others.
        assert_eq!(changed_selection("one", saved), None);
        assert_eq!(changed_selection("one;model=other", saved), None);
        assert_eq!(
            changed_selection(saved, "two;account rules=b;model=n;provider=p"),
            Some(vec!["account rules".to_owned(), "model".to_owned()])
        );
        assert_eq!(changed_selection("one", "two;model=m"), Some(vec![]));

        let directory = tempfile::tempdir().unwrap();
        let open = |request: &GenerateRequest, executor: &str, preparation: &str| {
            Journal::open(
                directory.path(),
                request,
                Some(executor.into()),
                preparation.into(),
                false,
            )
            .map(drop)
            .map_err(|error| error.to_string())
        };
        open(&request(), saved, "policy").unwrap();
        open(&request(), "one", "policy").unwrap();
        let model = "two;account rules=a;model=n;provider=p";
        let mut other = request();
        other.source_title = "Other".into();
        for (result, changed) in [
            (open(&request(), model, "policy"), "its model changed"),
            (
                open(&request(), saved, "other"),
                "its source policy changed",
            ),
            (
                open(&other, model, "policy"),
                "its request and model changed",
            ),
        ] {
            let message = result.unwrap_err();
            assert!(message.contains(changed), "{message}");
        }

        // The header keeps the plain identity, which older versions compare as a whole.
        let status = Journal::inspect(directory.path(), "recovery-test").unwrap();
        assert_eq!(status.executor.as_deref(), Some("one"));
        // Without the parts, as older versions leave it, no cause can be named.
        let parts = directory
            .path()
            .join("generations/recovery-test/identity.json");
        fs::remove_file(&parts).unwrap();
        let message = open(&request(), model, "policy").unwrap_err();
        assert!(message.contains("not recorded"), "{message}");
        assert!(message.contains("older version"), "{message}");
        // Continuing adds them.
        open(&request(), saved, "policy").unwrap();
        assert!(parts.exists());
    }
    /// Has an identity of everything, like the standalone executor, and names only the model.
    struct Settings(crate::model_configuration::ModelConfiguration, &'static str);
    impl ModelExecutor for Settings {
        fn recovery_identity(&self) -> Option<String> {
            Some(identity(&format!("{:?}{}", self.0, self.1)))
        }
        fn resume_configuration(&self) -> Option<ResumeModelConfiguration> {
            Some(ResumeModelConfiguration {
                version: 1,
                identity: self.recovery_identity()?,
                options: self.0.clone(),
                selection_fingerprint: String::new(),
                config_fingerprint: None,
            })
        }
        fn changed_configuration(&self, saved: &ResumeModelConfiguration) -> Option<String> {
            (saved.options.model != self.0.model).then(|| "model".into())
        }
        fn execute<'a>(&'a self, _: ModelRequest, _: &'a Cancellation) -> ModelFuture<'a> {
            panic!("only opened")
        }
    }
    #[test]
    fn a_refusal_names_changes_from_the_saved_model_settings() {
        let directory = tempfile::tempdir().unwrap();
        let original = crate::model_configuration::ModelConfiguration {
            config_path: "/config.toml".into(),
            profile: None,
            context: None,
            model: Some("one".into()),
            provider: None,
            endpoint: None,
            auth_profile: None,
            max_output_tokens: 1000,
            timeout: std::time::Duration::from_secs(1),
        };
        let open = |request: &GenerateRequest, model: &Settings, preparation: &str| {
            Journal::open_kind(
                directory.path(),
                request,
                model.recovery_identity(),
                preparation.into(),
                false,
                Kind::Create,
                Some(model),
            )
        };
        let refusal = |request: &GenerateRequest, model: &Settings, preparation: &str| {
            open(request, model, preparation).err().unwrap().to_string()
        };
        let saved = Settings(original.clone(), "file");
        let journal = open(&request(), &saved, "policy").unwrap();
        journal
            .save_model_configuration(saved.resume_configuration())
            .unwrap();
        drop(journal);

        let mut model = original.clone();
        model.model = Some("two".into());
        let mut timeout = original.clone();
        timeout.timeout *= 2;
        let mut several = model.clone();
        several.timeout *= 2;
        several.max_output_tokens *= 2;
        several.config_path = "/other.toml".into();
        for (options, changed) in [
            (model.clone(), "its model changed"),
            (timeout, "its timeout changed"),
            (
                several,
                "its model and timeout and output token limit and choice of model configuration file changed",
            ),
        ] {
            let message = refusal(&request(), &Settings(options, "file"), "policy");
            assert!(message.contains(changed), "{message}");
        }
        let edited = Settings(original, "edited file");
        let message = refusal(&request(), &edited, "policy");
        assert!(
            message.contains(
                "resumed: its model configuration file, or how its path was written, or the model \
                 options that it was last resumed with, changed"
            ),
            "{message}"
        );
        let mut other = request();
        other.source_title = "Other".into();
        let message = refusal(&other, &Settings(model, "file"), "other");
        assert!(
            message.contains("its request and source policy and model changed"),
            "{message}"
        );

        // Without saved settings, what else changed is still named.
        fs::remove_file(
            directory
                .path()
                .join("generations/recovery-test/model.json"),
        )
        .unwrap();
        let message = refusal(&other, &edited, "policy");
        assert!(
            message.contains("its request and model selection or settings changed"),
            "{message}"
        );
        let message = refusal(&request(), &edited, "policy");
        assert!(message.contains("not recorded"), "{message}");
        open(&request(), &saved, "policy").unwrap();
    }
    #[test]
    fn a_refusal_names_the_options_of_the_last_resume() {
        let directory = tempfile::tempdir().unwrap();
        let settings = |seconds| {
            let options = crate::model_configuration::ModelConfiguration {
                config_path: std::path::PathBuf::new(),
                profile: None,
                context: None,
                model: Some("one".into()),
                provider: None,
                endpoint: None,
                auth_profile: None,
                max_output_tokens: 1000,
                timeout: std::time::Duration::from_secs(seconds),
            };
            Settings(options, "discovered")
        };
        let create = |request: &GenerateRequest, model: &Settings| {
            Journal::open_kind(
                directory.path(),
                request,
                model.recovery_identity(),
                "policy".into(),
                false,
                Kind::Create,
                Some(model),
            )
        };
        // Created with one timeout, and resumed with another, which replaces the saved settings but
        // not their identity.
        let journal = create(&request(), &settings(120)).unwrap();
        let created = settings(120).resume_configuration().unwrap();
        let resumed = ResumeModelConfiguration {
            options: settings(300).0,
            ..created.clone()
        };
        for saved in [created, resumed] {
            journal.save_model_configuration(Some(saved)).unwrap();
        }
        drop(journal);

        let refusal =
            |request: &GenerateRequest| create(request, &settings(300)).err().unwrap().to_string();
        let message = refusal(&request());
        assert!(
            message.contains("resumed: the model options that it was last resumed with changed"),
            "{message}"
        );
        let mut other = request();
        other.source_title = "Other".into();
        let message = refusal(&other);
        assert!(
            message.contains(
                "resumed: its request and the model options that it was last resumed with changed"
            ),
            "{message}"
        );
        create(&request(), &settings(120)).unwrap();
    }
    #[test]
    fn ownership_versions_damage_and_changed_selection_fail_closed() {
        let directory = tempfile::tempdir().unwrap();
        let journal = open(directory.path(), false);
        assert!(matches!(
            Journal::open(
                directory.path(),
                &request(),
                Some("offline-model-v1".into()),
                "policy".into(),
                false
            ),
            Err(Error::Busy)
        ));
        drop(journal);
        assert!(
            Journal::open(
                directory.path(),
                &request(),
                Some("different".into()),
                "policy".into(),
                false
            )
            .is_err()
        );
        let journal = open(directory.path(), false);
        let mut future = journal.status.clone();
        future.version = 2;
        journal.write("status.json", &future).unwrap();
        drop(journal);
        assert!(
            Journal::open(
                directory.path(),
                &request(),
                Some("offline-model-v1".into()),
                "policy".into(),
                false
            )
            .is_err()
        );
        let path = directory
            .path()
            .join("generations/recovery-test/status.json");
        fs::write(&path, b"corrupt").unwrap();
        assert!(Journal::inspect(directory.path(), "recovery-test").is_err());
        assert_eq!(fs::read(path).unwrap(), b"corrupt");
    }
    #[cfg(unix)]
    #[test]
    fn symlink_generation_and_record_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("generations")).unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            directory.path().join("generations/recovery-test"),
        )
        .unwrap();
        assert!(Journal::open(directory.path(), &request(), None, "policy".into(), false).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}
