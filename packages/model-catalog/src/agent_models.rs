//! The models that each external agent listed last, so that a picker need not wait for the agent.
//!
//! The host records a list after the agent answered. A list belongs to one plugin, instance and
//! account, and to the very program that answered: when any of them changed, it is stale and not
//! offered. It is display data. It proves neither access nor that a model still exists, which only
//! the agent itself can tell when it starts.

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Directory below the state directory. Its name carries the format version.
const DIRECTORY: &str = "agent-models-v1";
const MAX_BYTES: u64 = 256 * 1024;
const MAX_LISTS: usize = 64;
const MAX_MODELS: usize = 128;
const MAX_ID_BYTES: usize = 256;
const MAX_NAME_BYTES: usize = 512;

/// Whose models a list holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentIdentity<'a> {
    plugin_id: &'a str,
    instance_id: &'a str,
    program: &'a str,
    account_reference: &'a str,
    /// Digest of everything that tells one account of the agent from another.
    account: String,
}

impl<'a> AgentIdentity<'a> {
    /// The agent, account and program of a configured `instance`.
    #[must_use]
    pub fn of(instance: &'a bcode_harness_models::HarnessInstance) -> Self {
        // Where the account is kept and who keeps it, never a credential.
        let binding = serde_json::to_string(&instance.auth).unwrap_or_default();
        Self {
            plugin_id: &instance.plugin_id,
            instance_id: &instance.instance_id,
            program: &instance.executable,
            account_reference: &instance.auth.profile,
            account: digest([instance.config_namespace.as_str(), &binding]),
        }
    }
}

/// One listed model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentModel {
    /// The agent's own name for the model.
    pub model_id: String,
    /// The name people know it by.
    pub display_name: String,
}

/// The models one agent listed last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentModelList {
    /// Plugin that runs the agent.
    pub plugin_id: String,
    /// Configured instance of the agent.
    pub instance_id: String,
    /// Nonsecret name of the account.
    pub account_reference: String,
    /// Version that the agent told when it listed them.
    pub version: String,
    /// The models, in the agent's order.
    pub models: Vec<AgentModel>,
    account: String,
    program: String,
    program_state: String,
    observed: u64,
}

impl AgentModelList {
    /// Whether this is the list of exactly this agent, account and program.
    #[must_use]
    pub fn belongs_to(&self, identity: &AgentIdentity<'_>) -> bool {
        self.plugin_id == identity.plugin_id
            && self.instance_id == identity.instance_id
            && self.account_reference == identity.account_reference
            && self.program == identity.program
            && self.account == identity.account
    }
}

/// Lengths are hashed too, so that two lists of parts never run together to the same text.
fn digest<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let mut text = String::new();
    for byte in hasher.finalize() {
        // Writing to a string cannot fail.
        let _ = std::fmt::Write::write_fmt(&mut text, format_args!("{byte:02x}"));
    }
    text
}

/// What changes when a program is replaced or updated, without running it. `None` if it is not
/// there.
fn program_state(program: &str) -> Option<String> {
    // An update often only points a link at another file.
    let path = fs::canonicalize(program).ok()?;
    let metadata = fs::metadata(&path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .unwrap_or_default();
    let mut parts = vec![
        path.to_string_lossy().into_owned(),
        metadata.len().to_string(),
        modified.as_nanos().to_string(),
    ];
    // Some installers give every file the same time.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        parts.extend([
            metadata.ino().to_string(),
            metadata.ctime().to_string(),
            metadata.ctime_nsec().to_string(),
        ]);
    }
    Some(digest(parts.iter().map(String::as_str)))
}

fn shown(text: &str, limit: usize) -> bool {
    !text.trim().is_empty() && text.len() <= limit && !text.chars().any(char::is_control)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn file(directory: &Path, identity: &AgentIdentity<'_>) -> PathBuf {
    let name = digest([identity.plugin_id, identity.instance_id, &identity.account]);
    directory.join(DIRECTORY).join(format!("{name}.json"))
}

/// Read one list; anything unusable is a miss. A list whose program changed is stale.
fn read(path: &Path) -> Option<AgentModelList> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let list: AgentModelList = serde_json::from_slice(&bytes).ok()?;
    let usable = !list.models.is_empty()
        && list.models.len() <= MAX_MODELS
        && shown(&list.plugin_id, MAX_ID_BYTES)
        && shown(&list.instance_id, MAX_ID_BYTES)
        && list.models.iter().all(|model| {
            shown(&model.model_id, MAX_ID_BYTES) && shown(&model.display_name, MAX_NAME_BYTES)
        })
        && program_state(&list.program).as_ref() == Some(&list.program_state);
    usable.then_some(list)
}

fn files(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory.join(DIRECTORY))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .take(4 * MAX_LISTS)
        .collect()
}

/// Every list that is not stale, at most one per instance: the one recorded last.
///
/// No agent is started and nothing is changed. Which account an instance uses now is for the
/// caller to compare with [`AgentModelList::belongs_to`] once it knows.
#[must_use]
pub fn load(directory: &Path) -> Vec<AgentModelList> {
    let mut lists: Vec<_> = files(directory)
        .iter()
        .filter_map(|path| read(path))
        .collect();
    lists.sort_by(|a, b| {
        (&a.plugin_id, &a.instance_id, b.observed).cmp(&(&b.plugin_id, &b.instance_id, a.observed))
    });
    lists.dedup_by(|a, b| a.plugin_id == b.plugin_id && a.instance_id == b.instance_id);
    lists
}

/// The list of exactly this agent, account and program, unless it is stale.
#[must_use]
pub fn load_for(directory: &Path, identity: &AgentIdentity<'_>) -> Option<AgentModelList> {
    read(&file(directory, identity)).filter(|list| list.belongs_to(identity))
}

/// Record what the agent just listed. Only its own complete answer belongs here.
///
/// Models without a printable name of bounded length are left out, as is what exceeds 128 models.
/// Beyond 64 lists the oldest go.
///
/// # Errors
/// Returns an error if the list cannot be written.
pub fn record(
    directory: &Path,
    identity: &AgentIdentity<'_>,
    version: &str,
    models: impl IntoIterator<Item = AgentModel>,
) -> io::Result<()> {
    let models: Vec<_> = models
        .into_iter()
        .filter(|model| {
            shown(&model.model_id, MAX_ID_BYTES) && shown(&model.display_name, MAX_NAME_BYTES)
        })
        .take(MAX_MODELS)
        .collect();
    let (false, Some(program_state)) = (models.is_empty(), program_state(identity.program)) else {
        return forget(directory, identity);
    };
    let list = AgentModelList {
        plugin_id: identity.plugin_id.to_owned(),
        instance_id: identity.instance_id.to_owned(),
        account_reference: identity.account_reference.to_owned(),
        version: version.to_owned(),
        models,
        account: identity.account.clone(),
        program: identity.program.to_owned(),
        program_state,
        observed: now(),
    };
    let bytes = serde_json::to_vec(&list)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let folder = directory.join(DIRECTORY);
    fs::create_dir_all(&folder)?;
    let mut temporary = tempfile::NamedTempFile::new_in(&folder)?;
    temporary.write_all(&bytes)?;
    bcode_confined_fs::persist(temporary, &file(directory, identity))?;
    prune(directory);
    Ok(())
}

/// Drop the list of this agent and account, such as after it was signed out.
///
/// # Errors
/// Returns an error if an existing list cannot be removed.
pub fn forget(directory: &Path, identity: &AgentIdentity<'_>) -> io::Result<()> {
    match fs::remove_file(file(directory, identity)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn prune(directory: &Path) {
    let mut files: Vec<_> = files(directory)
        .into_iter()
        .map(|path| {
            let modified = fs::metadata(&path).and_then(|metadata| metadata.modified());
            (modified.unwrap_or(SystemTime::UNIX_EPOCH), path)
        })
        .collect();
    if files.len() > MAX_LISTS {
        files.sort();
        for (_, path) in &files[..files.len() - MAX_LISTS] {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::{HarnessAuthBinding, HarnessAuthCustody, HarnessInstance};

    struct Agent {
        directory: tempfile::TempDir,
        program: String,
    }

    impl Agent {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let program = directory.path().join("agent");
            fs::write(&program, "one").unwrap();
            let program = program.to_str().unwrap().to_owned();
            Self { directory, program }
        }

        fn instance(&self, account: &str) -> HarnessInstance {
            HarnessInstance {
                instance_id: "agent".into(),
                plugin_id: "example.agent".into(),
                executable: self.program.clone(),
                config_namespace: account.into(),
                auth: HarnessAuthBinding {
                    provider_id: "example.agent".into(),
                    profile: "native".into(),
                    credential_namespace: account.into(),
                    custody: HarnessAuthCustody::NativeManaged,
                },
            }
        }

        fn record(&self, account: &str, model: &str) {
            record(
                self.directory.path(),
                &AgentIdentity::of(&self.instance(account)),
                "1.0",
                [AgentModel {
                    model_id: model.into(),
                    display_name: model.to_uppercase(),
                }],
            )
            .unwrap();
        }

        fn known(&self, account: &str) -> Option<String> {
            load_for(
                self.directory.path(),
                &AgentIdentity::of(&self.instance(account)),
            )
            .map(|list| list.models[0].model_id.clone())
        }
    }

    #[test]
    fn each_account_keeps_its_own_list() {
        let agent = Agent::new();
        agent.record("/home/a", "first");
        agent.record("/home/b", "second");
        assert_eq!(agent.known("/home/a").as_deref(), Some("first"));
        assert_eq!(agent.known("/home/b").as_deref(), Some("second"));
        assert_eq!(agent.known("/home/c"), None);
        // One row per instance, whose account the caller can tell.
        let lists = load(agent.directory.path());
        assert_eq!(lists.len(), 1);
        let of = |account: &str| lists[0].belongs_to(&AgentIdentity::of(&agent.instance(account)));
        assert_ne!(of("/home/a"), of("/home/b"));
        assert!(!of("/home/c"));
    }

    #[test]
    fn a_changed_or_missing_program_makes_its_list_stale() {
        let agent = Agent::new();
        agent.record("/home/a", "first");
        assert_eq!(load(agent.directory.path()).len(), 1);
        fs::write(&agent.program, "another version").unwrap();
        assert_eq!(load(agent.directory.path()), []);
        assert_eq!(agent.known("/home/a"), None);
        agent.record("/home/a", "second");
        assert_eq!(agent.known("/home/a").as_deref(), Some("second"));
        fs::remove_file(&agent.program).unwrap();
        assert_eq!(load(agent.directory.path()), []);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_points_to_another_version_makes_the_list_stale() {
        let mut agent = Agent::new();
        let (old, new) = (agent.program.clone(), format!("{}-new", agent.program));
        // A copy with the same contents, as of a wrapper that never changes.
        fs::copy(&old, &new).unwrap();
        let link = format!("{old}-link");
        std::os::unix::fs::symlink(&old, &link).unwrap();
        agent.program.clone_from(&link);
        agent.record("", "first");
        assert_eq!(agent.known("").as_deref(), Some("first"));
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&new, &link).unwrap();
        assert_eq!(agent.known(""), None);
    }

    #[test]
    fn unusable_files_are_misses_and_an_empty_answer_forgets() {
        let agent = Agent::new();
        agent.record("", "first");
        let path = file(
            agent.directory.path(),
            &AgentIdentity::of(&agent.instance("")),
        );
        assert!(!fs::read_to_string(&path).unwrap().contains("/home"));
        for bytes in [
            b"not JSON".to_vec(),
            vec![b' '; usize::try_from(MAX_BYTES).unwrap() + 1],
        ] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(load(agent.directory.path()), []);
        }
        agent.record("", "first");
        record(
            agent.directory.path(),
            &AgentIdentity::of(&agent.instance("")),
            "1.0",
            [],
        )
        .unwrap();
        assert!(!path.exists());
        forget(
            agent.directory.path(),
            &AgentIdentity::of(&agent.instance("")),
        )
        .unwrap();
    }

    #[test]
    fn the_number_of_lists_is_bounded() {
        let agent = Agent::new();
        for account in 0..MAX_LISTS + 5 {
            agent.record(&account.to_string(), "model");
        }
        assert_eq!(files(agent.directory.path()).len(), MAX_LISTS);
    }
}
