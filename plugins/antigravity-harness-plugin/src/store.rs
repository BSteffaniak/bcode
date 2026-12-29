//! Where `agy` has its sign-in: in the system's keyring, or in a file.
//!
//! `agy` 1.6.5 reads the file only while a variable says that it runs over SSH, whatever its value, and
//! the keyring otherwise. It has no setting for that. Bcode's server gives it none of these variables: one
//! that was started over SSH would lose a sign-in in the keyring. So `agy` itself is asked, first as it is,
//! and with [`OVER_SSH`] where it is signed out and has the file. What it is signed in with is used for all
//! that Bcode runs of this installation.
use crate::transport::{Launch, exit_code, home_command};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    process::Command,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// Has `agy` use its file. The other variables of SSH have shells read more of their settings.
pub const OVER_SSH: (&str, &str) = ("SSH_CONNECTION", "bcode");
/// The file, below the native directory.
const FILE: &str = "antigravity-cli/antigravity-oauth-token-unified";
/// How long `agy` may take to say whether somebody is signed in, however often it is asked for that.
pub const LIMIT: Duration = Duration::from_secs(8);
/// How long an answer is remembered.
const REMEMBERED: Duration = Duration::from_secs(30);
/// Answers for so many installations are remembered.
const MOST: usize = 32;

/// Where a sign-in is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Store {
    Keyring,
    File,
}

impl Store {
    /// What `agy` gets to use this one.
    pub fn environment(self) -> Option<(&'static str, &'static str)> {
        (self == Self::File).then_some(OVER_SSH)
    }

    pub fn select(self, command: &mut Command) {
        command.envs(self.environment());
    }
}

/// What `agy` says of an installation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignedIn {
    In(Store),
    Out,
    /// It did not answer, or failed.
    Unknown,
}

/// The program and the native directory.
type Installation = (PathBuf, PathBuf);

static KNOWN: Mutex<BTreeMap<Installation, (Instant, Store)>> = Mutex::new(BTreeMap::new());

fn known() -> MutexGuard<'static, BTreeMap<Installation, (Instant, Store)>> {
    KNOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn installation(launch: &Launch) -> Installation {
    (launch.executable.clone(), launch.gemini_dir.clone())
}

fn has_file(launch: &Launch) -> bool {
    launch.gemini_dir.join(FILE).is_file()
}

/// Whether there may be a keyring that `agy` can use.
fn has_keyring() -> bool {
    !cfg!(target_os = "linux") || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
}

/// Ask `agy` now.
pub fn look(launch: &Launch) -> SignedIn {
    let limit = launch.timeout.min(LIMIT);
    let begun = launch.clock.now();
    let is_in = |store: Store| {
        let mut asked = launch.clone();
        asked.timeout = limit.saturating_sub(launch.clock.now().duration_since(begun));
        // Its home directory is kept until it ends.
        let (mut command, _home) = home_command(&asked, std::env::home_dir().as_deref()).ok()?;
        command.args(["login", "--status"]);
        store.select(&mut command);
        // Another failure says nothing of the sign-in.
        match exit_code(&asked, command)? {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }
    };
    match is_in(Store::Keyring) {
        Some(true) => SignedIn::In(Store::Keyring),
        Some(false) if has_file(launch) => match is_in(Store::File) {
            Some(true) => SignedIn::In(Store::File),
            Some(false) => SignedIn::Out,
            None => SignedIn::Unknown,
        },
        Some(false) => SignedIn::Out,
        None => SignedIn::Unknown,
    }
}

/// Which one `agy` has to use here. It is only asked where there is a file.
pub fn of(launch: &Launch) -> Store {
    if !has_file(launch) {
        return Store::Keyring;
    }
    let installation = installation(launch);
    if let Some((at, store)) = known().get(&installation)
        && at.elapsed() < REMEMBERED
    {
        return *store;
    }
    let store = match look(launch) {
        SignedIn::In(store) => store,
        SignedIn::Out | SignedIn::Unknown => Store::Keyring,
    };
    let mut known = known();
    if known.len() >= MOST {
        known.pop_first();
    }
    let before = known.insert(installation, (Instant::now(), store));
    drop(known);
    if store == Store::File && before.is_none_or(|(_, before)| before != store) && has_keyring() {
        tracing::info!(
            target: "bcode_antigravity_harness_plugin",
            "Antigravity is signed out in the keyring, so its sign-in in a file is used"
        );
    }
    store
}

/// Have the next use ask again: somebody may have signed in or out.
pub fn forget(launch: &Launch) {
    known().remove(&installation(launch));
}
