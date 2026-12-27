//! Finds installed `OpenCode` programs in the host's own search path.
//!
//! Nothing is installed, signed in or written into Bcode's configuration. A version that this
//! adapter does not work with is listed as unsupported and never started as a server.
use crate::auth::Offer;
use crate::config::InstanceConfig;
use crate::server::{Launch, is_supported};
use crate::{AUTH_PROVIDER_ID, PLUGIN_ID};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAuthBinding, HarnessAuthCustody,
    HarnessCandidateExecutableIdentity, HarnessCandidateReadiness, HarnessCandidatesRequest,
    HarnessCandidatesResponse, HarnessCandidatesResponseKind, HarnessFailure,
    HarnessInstallationCandidate, HarnessInstance, HarnessPrepareCandidateRequest,
    HarnessPrepareCandidateResponse, HarnessPrepareCandidateResponseKind, HarnessPreparedCandidate,
    MAX_HARNESS_CANDIDATES,
};
use bcode_provider_auth_models::managed::AuthReadiness;
use bmux_plugin_sdk::author;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const MAX_PATH_BYTES: usize = 16 * 1024;
/// Limit of the version check, and of the start and each request of the account check.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

struct SearchEnvironment {
    directories: Vec<PathBuf>,
    path_complete: bool,
    home: PathBuf,
    namespace: PathBuf,
}

impl SearchEnvironment {
    fn from_values(
        path: &std::ffi::OsStr,
        home: PathBuf,
        data_home: Option<PathBuf>,
    ) -> Result<Self, HarnessFailure> {
        if path.len() > MAX_PATH_BYTES || !home.is_absolute() {
            return Err(HarnessFailure::Policy);
        }
        let mut directories = Vec::new();
        let mut seen = BTreeSet::new();
        let mut path_complete = true;
        for directory in std::env::split_paths(path) {
            if !directory.is_absolute() {
                path_complete = false;
                continue;
            }
            if seen.insert(directory.as_os_str().to_owned()) {
                directories.push(directory);
            }
        }
        // As OpenCode itself does, a relative directory counts as none.
        let namespace = data_home
            .filter(|directory| directory.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"))
            .join("opencode");
        Ok(Self {
            directories,
            path_complete,
            home,
            namespace,
        })
    }

    fn trusted_host() -> Result<Self, HarnessFailure> {
        let path = std::env::var_os("PATH").ok_or(HarnessFailure::Unavailable)?;
        let home = std::env::var_os("HOME").ok_or(HarnessFailure::Unavailable)?;
        let data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        Self::from_values(&path, home.into(), data_home)
    }
}

fn search_candidates(
    input: &SearchEnvironment,
    mut resolve: impl FnMut(&Path) -> Result<Option<HarnessCandidateExecutableIdentity>, HarnessFailure>,
) -> (Vec<HarnessCandidateExecutableIdentity>, bool) {
    let name = if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    };
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    let mut complete = input.path_complete;
    for directory in &input.directories {
        let identity = match resolve(&directory.join(name)) {
            Ok(Some(identity)) => identity,
            Ok(None) => continue,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if !seen.insert(identity.canonical_path.clone()) {
            continue;
        }
        if found.len() == MAX_HARNESS_CANDIDATES {
            complete = false;
            continue;
        }
        found.push(identity);
    }
    (found, complete)
}

fn executable_identity(
    path: &Path,
) -> Result<Option<HarnessCandidateExecutableIdentity>, HarnessFailure> {
    let canonical = match std::fs::canonicalize(path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(HarnessFailure::Unavailable),
    };
    let metadata = std::fs::metadata(&canonical).map_err(|_| HarnessFailure::Unavailable)?;
    if !metadata.is_file() {
        return Ok(None);
    }
    #[cfg(unix)]
    let file_key = {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.permissions().mode() & 0o111 == 0 {
            return Ok(None);
        }
        Some(format!("{}:{}", metadata.dev(), metadata.ino()))
    };
    #[cfg(not(unix))]
    let file_key = None;
    let invocation = path.to_str().ok_or(HarnessFailure::Policy)?;
    let canonical_path: String = canonical.to_str().ok_or(HarnessFailure::Policy)?.into();
    Ok(Some(HarnessCandidateExecutableIdentity {
        invocation_path: (invocation != canonical_path).then(|| invocation.to_owned()),
        canonical_path,
        byte_len: metadata.len(),
        modified_unix_nanos: metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
            .and_then(|value| u64::try_from(value.as_nanos()).ok()),
        file_key,
    }))
}

/// Whether the `OpenCode` of `launch` can work, and with what.
fn inspect_account(launch: &Launch) -> (HarnessCandidateReadiness, Option<String>) {
    if !launch.data_directory.is_dir() {
        // Looking would create it.
        return (HarnessCandidateReadiness::Unknown, None);
    }
    match Offer::ask(launch) {
        Ok(offer) if offer.readiness() != AuthReadiness::Ready => {
            (HarnessCandidateReadiness::LoginRequired, None)
        }
        Ok(offer) => (
            HarnessCandidateReadiness::ExistingNativeLogin,
            (!offer.has_account).then(|| "no account, only models that need none".to_owned()),
        ),
        Err(_) => (HarnessCandidateReadiness::Unknown, None),
    }
}

fn discover(input: &SearchEnvironment, state_root: Option<&Path>) -> HarnessCandidatesResponseKind {
    let (executables, mut complete) = search_candidates(input, executable_identity);
    let mut candidates = Vec::new();
    for identity in executables {
        let launch = Launch {
            executable: PathBuf::from(identity.invocation()),
            data_directory: input.namespace.clone(),
            working_directory: input.home.clone(),
            timeout: PROBE_TIMEOUT,
            deadline: None,
            own_database: false,
            project_config: false,
            state_root: state_root.map(Path::to_path_buf),
        }
        .somewhere();
        let Ok(version) = launch.version() else {
            complete = false;
            continue;
        };
        let (readiness, sign_in) = if is_supported(&version) {
            inspect_account(&launch)
        } else {
            (HarnessCandidateReadiness::Unsupported, None)
        };
        if executable_identity(&launch.executable)
            .ok()
            .flatten()
            .as_ref()
            != Some(&identity)
        {
            complete = false;
            continue;
        }
        let Some(config_namespace) = input.namespace.to_str() else {
            complete = false;
            continue;
        };
        candidates.push(HarnessInstallationCandidate {
            plugin_id: PLUGIN_ID.into(),
            executable: identity,
            native_version: version.to_string(),
            config_namespace: config_namespace.into(),
            custody: HarnessAuthCustody::NativeManaged,
            readiness,
            sign_in,
        });
    }
    HarnessCandidatesResponseKind::Candidates {
        candidates,
        complete,
    }
}

fn prepare_from_discovery(
    request: &HarnessPrepareCandidateRequest,
    fresh: HarnessCandidatesResponseKind,
) -> Result<HarnessPreparedCandidate, HarnessFailure> {
    request
        .validate()
        .map_err(|_| HarnessFailure::InvalidRequest)?;
    if request.candidate.plugin_id != PLUGIN_ID {
        return Err(HarnessFailure::InvalidRequest);
    }
    let HarnessCandidatesResponseKind::Candidates { candidates, .. } = fresh else {
        return Err(HarnessFailure::Unavailable);
    };
    let candidate = candidates
        .into_iter()
        .find(|candidate| candidate == &request.candidate)
        .ok_or(HarnessFailure::Conflict)?;
    let instance = HarnessInstance {
        instance_id: request.instance_id.clone(),
        plugin_id: PLUGIN_ID.into(),
        executable: candidate.executable.invocation().to_owned(),
        config_namespace: candidate.config_namespace.clone(),
        auth: HarnessAuthBinding {
            provider_id: AUTH_PROVIDER_ID.into(),
            profile: "native".into(),
            credential_namespace: candidate.config_namespace.clone(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    };
    instance
        .validate()
        .map_err(|_| HarnessFailure::InvalidRequest)?;
    let adapter_instance = InstanceConfig {
        executable: instance.executable.clone(),
        data_dir: instance.config_namespace.clone(),
        agent: None,
        own_database: false,
        project_config: false,
    };
    let adapter_settings =
        serde_json::to_value(&adapter_instance).map_err(|_| HarnessFailure::InvalidRequest)?;
    let decoded: InstanceConfig = serde_json::from_value(adapter_settings.clone())
        .map_err(|_| HarnessFailure::InvalidRequest)?;
    decoded
        .validate_for(&instance)
        .map_err(|_| HarnessFailure::Policy)?;
    Ok(HarnessPreparedCandidate {
        candidate,
        instance,
        adapter_settings,
    })
}

/// Serve `discover_candidates`.
pub fn discover_response(
    request: &HarnessCandidatesRequest,
    state_root: Option<&Path>,
) -> author::Result<HarnessCandidatesResponse> {
    if request.validate().is_err() {
        return Err(author::Error::service(
            "invalid_request",
            "Invalid candidates request",
        ));
    }
    let kind = match SearchEnvironment::trusted_host() {
        Ok(env) => discover(&env, state_root),
        Err(failure) => HarnessCandidatesResponseKind::Failure { response: failure },
    };
    let response = HarnessCandidatesResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request.request_id.clone(),
        plugin_id: PLUGIN_ID.into(),
        kind,
    };
    response.validate_for(request, PLUGIN_ID).map_err(|_| {
        author::Error::service("invalid_response", "Candidates response failed validation")
    })?;
    Ok(response)
}

/// Serve `prepare_candidate`.
pub fn prepare_response(
    request: &HarnessPrepareCandidateRequest,
    state_root: Option<&Path>,
) -> author::Result<HarnessPrepareCandidateResponse> {
    if request.validate().is_err() {
        return Err(author::Error::service(
            "invalid_request",
            "Invalid prepare request",
        ));
    }
    let prepared = SearchEnvironment::trusted_host()
        .and_then(|env| prepare_from_discovery(request, discover(&env, state_root)));
    let kind = match prepared {
        Ok(prepared) => HarnessPrepareCandidateResponseKind::Prepared {
            response: Box::new(prepared),
        },
        Err(failure) => HarnessPrepareCandidateResponseKind::Failure { response: failure },
    };
    let response = HarnessPrepareCandidateResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request.request_id.clone(),
        plugin_id: PLUGIN_ID.into(),
        kind,
    };
    response.validate_for(request, PLUGIN_ID).map_err(|_| {
        author::Error::service(
            "invalid_response",
            "Prepare candidate response failed validation",
        )
    })?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(data_home: Option<&str>) -> SearchEnvironment {
        SearchEnvironment::from_values(
            std::ffi::OsStr::new("/a:relative:/b:/a"),
            "/home/user".into(),
            data_home.map(PathBuf::from),
        )
        .unwrap()
    }

    #[test]
    fn the_search_knows_what_it_left_out() {
        let input = environment(None);
        assert_eq!(input.directories, [Path::new("/a"), Path::new("/b")]);
        assert!(!input.path_complete);
        assert_eq!(
            input.namespace,
            Path::new("/home/user/.local/share/opencode")
        );
        assert_eq!(
            environment(Some("/data")).namespace,
            Path::new("/data/opencode")
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_old_version_is_listed_as_unsupported() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("opencode");
        std::fs::write(&program, "#!/bin/sh\necho 1.19.0\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let input = SearchEnvironment::from_values(
            directory.path().as_os_str(),
            directory.path().to_owned(),
            None,
        )
        .unwrap();
        let HarnessCandidatesResponseKind::Candidates { candidates, .. } = discover(&input, None)
        else {
            panic!("no candidates");
        };
        assert_eq!(candidates[0].native_version, "1.19.0");
        assert_eq!(
            candidates[0].readiness,
            HarnessCandidateReadiness::Unsupported
        );
        assert!(!input.namespace.exists());
    }
}
