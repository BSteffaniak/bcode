//! Machines registered by the owner, and the short-lived tokens they sign in for.
//!
//! A machine holds an Ed25519 key and the broker holds only its public half, so registering a
//! machine never moves a secret. The machine signs a brief assertion to get a token and repeats
//! that whenever the token nears expiry. Removing a machine ends its access to the broker
//! immediately, including sign-in tokens it already holds.
use crate::leases::{digest, random_id};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    path::{Path, PathBuf},
};

const TOKEN_SECONDS: u64 = 900;
const MAXIMUM_ASSERTION_SECONDS: u64 = 120;
/// Tolerated difference between the machine's clock and the broker's.
const CLOCK_SKEW_SECONDS: u64 = 30;
const MAXIMUM_ASSERTION_BYTES: usize = 4096;
const MAXIMUM_MACHINES: usize = 1024;
const MAXIMUM_TOKENS_PER_MACHINE: usize = 64;
const MAXIMUM_CREDENTIALS_PER_MACHINE: usize = 64;
const MAXIMUM_REGISTRY_BYTES: u64 = 4 * 1024 * 1024;
const REGISTRY_VERSION: u32 = 1;

/// A machine the owner admitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    /// Ed25519 public key, base64url without padding.
    pub public_key: String,
    /// Names of the credentials the machine may use.
    pub credentials: BTreeSet<String>,
    /// Absolute UNIX-seconds end of the registration, when it has one.
    #[serde(default)]
    pub expires_at: Option<u64>,
    /// Input and output tokens it may use in one UTC day, without cached input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_tokens: Option<u64>,
    /// Credentials it asked for and was not granted.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub requested: BTreeSet<String>,
}

impl Machine {
    fn active(&self, now: u64) -> bool {
        self.expires_at.is_none_or(|expires_at| expires_at > now)
    }
}

/// Why a request was denied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    /// The caller did not prove it is an owner or an active, registered machine.
    Unauthenticated,
    /// The caller is known but may not do this: a machine lacks the credential or tries to
    /// administer, or an owner tries what only a machine does.
    Forbidden,
    /// The machine or owner already holds as many tokens as it may.
    TooManyTokens,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assertion {
    iss: String,
    aud: String,
    iat: u64,
    exp: u64,
    jti: String,
}

/// The machine list as stored on disk. It holds no secret.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    version: u32,
    machines: BTreeMap<String, Machine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Subject {
    Owner(String),
    Machine(String),
}

struct Token {
    subject: Subject,
    expires_at: u64,
}

/// Registered machines, their live tokens and recently used assertions.
pub struct Machines {
    audience: String,
    /// Owner device public keys by identifier, from the broker's own configuration.
    owners: BTreeMap<String, String>,
    file: Option<PathBuf>,
    registered: BTreeMap<String, Machine>,
    /// Removed machines that the file still lists, because saving failed.
    unsaved_removals: BTreeSet<String>,
    tokens: BTreeMap<[u8; 32], Token>,
    used_assertions: BTreeMap<(String, String), u64>,
}

fn bounded_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn valid_public_key(key: &str) -> bool {
    key.len() == 43 && DecodingKey::from_ed_components(key).is_ok()
}

fn read_registry(path: &Path) -> Result<BTreeMap<String, Machine>, &'static str> {
    use std::io::Read as _;
    const FAILED: &str = "machine registry is unreadable";
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(_) => return Err(FAILED),
    };
    let mut bytes = Vec::new();
    file.take(MAXIMUM_REGISTRY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| FAILED)?;
    if bytes.len() as u64 > MAXIMUM_REGISTRY_BYTES {
        return Err(FAILED);
    }
    let registry: Registry = serde_json::from_slice(&bytes).map_err(|_| FAILED)?;
    if registry.version != REGISTRY_VERSION {
        return Err("machine registry has an unsupported version");
    }
    Ok(registry.machines)
}

/// Replace the registry file so that a crash leaves either the old or the new list.
fn write_registry(path: &Path, machines: &BTreeMap<String, Machine>) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("registry has no directory"))?;
    std::fs::create_dir_all(parent)?;
    let bytes = serde_json::to_vec(&Registry {
        version: REGISTRY_VERSION,
        machines: machines.clone(),
    })?;
    // `read_registry` refuses a larger file, and the broker would not start with it.
    if bytes.len() as u64 > MAXIMUM_REGISTRY_BYTES {
        return Err(std::io::Error::other("registry is too large"));
    }
    let staged = path.with_extension("new");
    let mut file = std::fs::File::create(&staged)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&staged, path)?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

impl Machines {
    /// Accept assertions addressed to `audience`, the broker's own origin.
    #[must_use]
    pub const fn new(audience: String) -> Self {
        Self {
            audience,
            owners: BTreeMap::new(),
            file: None,
            registered: BTreeMap::new(),
            unsaved_removals: BTreeSet::new(),
            tokens: BTreeMap::new(),
            used_assertions: BTreeMap::new(),
        }
    }

    /// Load the machine list from `file` and keep it there, administered by `owners`.
    ///
    /// # Errors
    /// * An owner identifier or public key is malformed
    /// * The existing list is unreadable, damaged or has an unsupported version; it is left
    ///   unchanged
    pub fn open(
        audience: String,
        owners: BTreeMap<String, String>,
        file: PathBuf,
    ) -> Result<Self, &'static str> {
        if !owners
            .iter()
            .all(|(id, key)| bounded_name(id) && valid_public_key(key))
        {
            return Err("invalid broker owner");
        }
        let registered = read_registry(&file)?;
        Ok(Self {
            owners,
            registered,
            file: Some(file),
            ..Self::new(audience)
        })
    }

    /// The registered machines by identifier.
    #[must_use]
    pub const fn list(&self) -> &BTreeMap<String, Machine> {
        &self.registered
    }

    /// Register a machine, or replace its registration. Replacing it ends its current tokens.
    ///
    /// # Errors
    /// * The identifier, public key or credential list is malformed
    /// * The identifier belongs to an owner
    /// * Too many machines are registered
    /// * The list could not be saved; the previous registration stays in force
    pub fn register(&mut self, id: &str, machine: Machine) -> Result<(), &'static str> {
        if !bounded_name(id)
            || self.owners.contains_key(id)
            || !valid_public_key(&machine.public_key)
            || machine.credentials.len() > MAXIMUM_CREDENTIALS_PER_MACHINE
            || !machine.credentials.iter().all(|name| bounded_name(name))
        {
            return Err("invalid_machine");
        }
        if !self.registered.contains_key(id) && self.registered.len() >= MAXIMUM_MACHINES {
            return Err("too_many_machines");
        }
        let mut changed = self.registered.clone();
        changed.insert(id.to_owned(), machine);
        self.save(changed)?;
        self.end_tokens(id);
        Ok(())
    }

    /// End a machine's access to the broker, including sign-in tokens it already holds. Returns
    /// whether it existed.
    ///
    /// A credential the broker handed out, such as a GitHub token, stays valid until it expires.
    ///
    /// # Errors
    /// * The list could not be saved. The machine's access has still ended until a restart;
    ///   removing it again tries again to save
    pub fn remove(&mut self, id: &str) -> Result<bool, &'static str> {
        self.end_tokens(id);
        let mut changed = self.registered.clone();
        if changed.remove(id).is_none() && !self.unsaved_removals.contains(id) {
            return Ok(false);
        }
        if let Err(error) = self.save(changed) {
            // Removal is a security action, so it takes effect even when it cannot be recorded.
            self.registered.remove(id);
            self.unsaved_removals.insert(id.to_owned());
            return Err(error);
        }
        Ok(true)
    }

    /// Note that a machine asks for a credential. Returns whether the machine exists.
    ///
    /// # Errors
    /// * The list could not be saved; nothing changed
    pub fn request(&mut self, id: &str, credential: &str) -> Result<bool, &'static str> {
        self.change(id, |machine| {
            if !machine.credentials.contains(credential) {
                machine.requested.insert(credential.to_owned());
            }
        })
    }

    /// Let a machine use one more credential. Returns whether the machine exists.
    ///
    /// # Errors
    /// * The list could not be saved; nothing changed
    pub fn grant(&mut self, id: &str, credential: &str) -> Result<bool, &'static str> {
        self.change(id, |machine| {
            machine.requested.remove(credential);
            machine.credentials.insert(credential.to_owned());
        })
    }

    fn change(
        &mut self,
        id: &str,
        change: impl FnOnce(&mut Machine),
    ) -> Result<bool, &'static str> {
        let mut changed = self.registered.clone();
        let Some(machine) = changed.get_mut(id) else {
            return Ok(false);
        };
        change(machine);
        if self.registered.get(id) != Some(machine) {
            self.save(changed)?;
        }
        Ok(true)
    }

    /// A machine's daily limit of tokens, when it has one.
    #[must_use]
    pub fn daily_tokens(&self, id: &str) -> Option<u64> {
        self.registered.get(id)?.daily_tokens
    }

    fn end_tokens(&mut self, id: &str) {
        self.tokens
            .retain(|_, token| !matches!(&token.subject, Subject::Machine(name) if name == id));
    }

    fn save(&mut self, machines: BTreeMap<String, Machine>) -> Result<(), &'static str> {
        if let Some(file) = &self.file {
            write_registry(file, &machines).map_err(|_| "registry_not_saved")?;
        }
        self.registered = machines;
        self.unsaved_removals.clear();
        Ok(())
    }

    /// Exchange a machine's or owner's signed assertion for a token and its UNIX-seconds expiry.
    ///
    /// # Errors
    /// * [`Denied::Unauthenticated`] for any invalid, expired, repeated or unknown assertion, or
    ///   when no random token can be generated
    /// * [`Denied::TooManyTokens`] when the signer holds too many live tokens
    pub fn sign_in(&mut self, assertion: &str, now: u64) -> Result<(String, u64), Denied> {
        self.tokens.retain(|_, token| token.expires_at > now);
        self.used_assertions
            .retain(|_, expires_at| expires_at.saturating_add(CLOCK_SKEW_SECONDS) > now);
        let (subject, claims) = self.verify(assertion, now)?;
        let registration_end = match &subject {
            Subject::Machine(id) => self.registered.get(id).and_then(|found| found.expires_at),
            Subject::Owner(_) => None,
        };
        let expires_at = registration_end
            .unwrap_or(u64::MAX)
            .min(now.saturating_add(TOKEN_SECONDS));
        if self
            .tokens
            .values()
            .filter(|token| token.subject == subject)
            .count()
            >= MAXIMUM_TOKENS_PER_MACHINE
        {
            return Err(Denied::TooManyTokens);
        }
        let token = random_id().map_err(|_| Denied::Unauthenticated)?;
        self.used_assertions
            .insert((claims.iss, claims.jti), claims.exp);
        self.tokens.insert(
            digest(&token),
            Token {
                subject,
                expires_at,
            },
        );
        Ok((token, expires_at))
    }

    fn subject(&self, token: &str, now: u64) -> Result<&Subject, Denied> {
        self.tokens
            .get(&digest(token))
            .filter(|token| token.expires_at > now)
            .map(|token| &token.subject)
            .ok_or(Denied::Unauthenticated)
    }

    /// Check that `token` belongs to an owner, who may administer machines.
    ///
    /// # Errors
    /// * [`Denied::Unauthenticated`] when the token is unknown or expired
    /// * [`Denied::Forbidden`] when it belongs to a machine
    pub fn authorize_owner(&self, token: &str, now: u64) -> Result<(), Denied> {
        match self.subject(token, now)? {
            Subject::Owner(_) => Ok(()),
            Subject::Machine(_) => Err(Denied::Forbidden),
        }
    }

    /// The active machine `token` belongs to.
    ///
    /// # Errors
    /// * [`Denied::Unauthenticated`] when the token is unknown or expired
    /// * [`Denied::Forbidden`] when it belongs to an owner
    pub fn active_machine(&self, token: &str, now: u64) -> Result<String, Denied> {
        match self.subject(token, now)? {
            Subject::Owner(_) => Err(Denied::Forbidden),
            Subject::Machine(id) => self
                .registered
                .get(id)
                .filter(|machine| machine.active(now))
                .map(|_| id.clone())
                .ok_or(Denied::Unauthenticated),
        }
    }

    /// Check that `token` belongs to an active machine that may use `credential`. An owner may use
    /// every credential.
    ///
    /// # Errors
    /// * [`Denied::Unauthenticated`] when the token is unknown or expired
    /// * [`Denied::Forbidden`] when the machine was not granted the credential
    pub fn authorize(&self, token: &str, credential: &str, now: u64) -> Result<&str, Denied> {
        let id = match self.subject(token, now)? {
            Subject::Owner(id) => return Ok(id),
            Subject::Machine(id) => id,
        };
        let machine = self
            .registered
            .get(id)
            .filter(|machine| machine.active(now))
            .ok_or(Denied::Unauthenticated)?;
        if !machine.credentials.contains(credential) {
            return Err(Denied::Forbidden);
        }
        Ok(id)
    }

    fn verify(&self, assertion: &str, now: u64) -> Result<(Subject, Assertion), Denied> {
        const DENIED: Denied = Denied::Unauthenticated;
        if assertion.len() > MAXIMUM_ASSERTION_BYTES {
            return Err(DENIED);
        }
        let header = decode_header(assertion).map_err(|_| DENIED)?;
        let id = header.kid.ok_or(DENIED)?;
        if header.alg != Algorithm::EdDSA {
            return Err(DENIED);
        }
        let (public_key, subject) = match self.owners.get(&id) {
            Some(key) => (key, Subject::Owner(id.clone())),
            None => self
                .registered
                .get(&id)
                .filter(|machine| machine.active(now))
                .map(|machine| (&machine.public_key, Subject::Machine(id.clone())))
                .ok_or(DENIED)?,
        };
        let key = DecodingKey::from_ed_components(public_key).map_err(|_| DENIED)?;
        // The library reads the system clock; times are checked below against the broker's.
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.validate_exp = false;
        validation.set_audience(&[self.audience.as_str()]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        let claims = decode::<Assertion>(assertion, &key, &validation)
            .map_err(|_| DENIED)?
            .claims;
        if claims.iss != id
            || claims.aud != self.audience
            || claims.exp.saturating_add(CLOCK_SKEW_SECONDS) <= now
            || claims.iat > now.saturating_add(CLOCK_SKEW_SECONDS)
            || claims.exp <= claims.iat
            || claims.exp - claims.iat > MAXIMUM_ASSERTION_SECONDS
            || !bounded_name(&claims.jti)
            || self
                .used_assertions
                .contains_key(&(id.clone(), claims.jti.clone()))
        {
            return Err(DENIED);
        }
        Ok((subject, claims))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header};

    pub const AUDIENCE: &str = "https://broker.example";
    /// RFC 8037 appendix A test key.
    const SEED: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];
    const PUBLIC_KEY: &str = "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo";

    pub fn machine(credentials: &[&str]) -> Machine {
        Machine {
            public_key: PUBLIC_KEY.into(),
            credentials: credentials.iter().map(|&name| name.to_owned()).collect(),
            expires_at: None,
            daily_tokens: None,
            requested: BTreeSet::new(),
        }
    }

    pub fn assertion_with(seed: [u8; 32], id: &str, claims: &serde_json::Value) -> String {
        let mut der = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        der.extend(seed);
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some(id.into());
        jsonwebtoken::encode(&header, claims, &EncodingKey::from_ed_der(&der)).expect("assertion")
    }

    pub fn assertion(id: &str, jti: &str, now: u64) -> String {
        assertion_with(SEED, id, &claims(id, jti, now))
    }

    fn claims(id: &str, jti: &str, now: u64) -> serde_json::Value {
        serde_json::json!({"iss": id, "aud": AUDIENCE, "iat": now, "exp": now + 60, "jti": jti})
    }

    fn registered() -> Machines {
        let mut machines = Machines::new(AUDIENCE.into());
        machines
            .register("vm-a", machine(&["openai"]))
            .expect("register");
        machines
    }

    #[test]
    fn a_registered_machine_signs_in_and_uses_only_its_credentials() {
        let mut machines = registered();
        let (token, expires_at) = machines
            .sign_in(&assertion("vm-a", "one", 1_000), 1_000)
            .expect("token");
        assert_eq!(expires_at, 1_900);
        assert_eq!(machines.authorize(&token, "openai", 1_899), Ok("vm-a"));
        assert_eq!(
            machines.authorize(&token, "github", 1_000),
            Err(Denied::Forbidden)
        );
        assert_eq!(
            machines.authorize(&token, "openai", 1_900),
            Err(Denied::Unauthenticated)
        );
        // Signing in again renews access without the owner.
        let (renewed, _) = machines
            .sign_in(&assertion("vm-a", "two", 1_800), 1_800)
            .expect("renewed");
        assert_eq!(machines.authorize(&renewed, "openai", 1_900), Ok("vm-a"));
    }

    #[test]
    fn removing_a_machine_ends_tokens_it_already_holds() {
        let mut machines = registered();
        let (token, _) = machines
            .sign_in(&assertion("vm-a", "one", 1_000), 1_000)
            .expect("token");
        assert_eq!(machines.remove("vm-a"), Ok(true));
        assert_eq!(
            machines.authorize(&token, "openai", 1_001),
            Err(Denied::Unauthenticated)
        );
        assert_eq!(
            machines.sign_in(&assertion("vm-a", "two", 1_001), 1_001),
            Err(Denied::Unauthenticated)
        );
        // Registering the same name again does not revive an old token.
        machines
            .register("vm-a", machine(&["openai"]))
            .expect("register");
        assert!(machines.authorize(&token, "openai", 1_002).is_err());
    }

    #[test]
    fn a_registration_expiry_bounds_its_tokens() {
        let mut machines = Machines::new(AUDIENCE.into());
        let mut expiring = machine(&["openai"]);
        expiring.expires_at = Some(1_100);
        machines.register("vm-a", expiring).expect("register");
        let (_, expires_at) = machines
            .sign_in(&assertion("vm-a", "one", 1_000), 1_000)
            .expect("token");
        assert_eq!(expires_at, 1_100);
        assert!(
            machines
                .sign_in(&assertion("vm-a", "two", 1_100), 1_100)
                .is_err()
        );
    }

    #[test]
    fn repeated_foreign_and_stale_assertions_are_denied() {
        let mut machines = registered();
        let first = assertion("vm-a", "one", 1_000);
        machines.sign_in(&first, 1_000).expect("token");
        assert!(machines.sign_in(&first, 1_001).is_err(), "repeated");
        // Another key claiming to be this machine.
        let forged = assertion_with([7; 32], "vm-a", &claims("vm-a", "two", 1_000));
        assert!(machines.sign_in(&forged, 1_000).is_err(), "wrong key");
        assert!(
            machines
                .sign_in(&assertion("vm-b", "three", 1_000), 1_000)
                .is_err(),
            "unregistered"
        );
        for (field, value) in [
            ("aud", serde_json::json!("https://other.example")),
            ("iss", serde_json::json!("vm-b")),
            ("exp", serde_json::json!(5_000)),
            ("exp", serde_json::json!(900)),
            ("iat", serde_json::json!(1_031)),
            ("jti", serde_json::json!("")),
        ] {
            let mut changed = claims("vm-a", "four", 1_000);
            changed[field] = value;
            assert!(
                machines
                    .sign_in(&assertion_with(SEED, "vm-a", &changed), 1_000)
                    .is_err(),
                "{changed}"
            );
        }
        assert!(
            machines
                .sign_in(&assertion("vm-a", "five", 1_000), 1_090)
                .is_err(),
            "expired"
        );
    }

    #[test]
    fn malformed_registrations_are_rejected() {
        let mut machines = Machines::new(AUDIENCE.into());
        for id in ["", "a/b", "a b"] {
            assert!(machines.register(id, machine(&[])).is_err());
        }
        let mut invalid = machine(&[]);
        invalid.public_key = "short".into();
        assert!(machines.register("vm-a", invalid).is_err());
    }

    pub fn owned(file: PathBuf) -> Machines {
        let owners = BTreeMap::from([("laptop".to_owned(), PUBLIC_KEY.to_owned())]);
        Machines::open(AUDIENCE.into(), owners, file).expect("registry")
    }

    #[test]
    fn the_machine_list_survives_a_restart_but_tokens_do_not() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("broker/machines.json");
        let mut machines = owned(file.clone());
        machines
            .register("vm-a", machine(&["openai"]))
            .expect("register");
        machines
            .register("vm-b", machine(&["openai"]))
            .expect("register");
        assert_eq!(machines.remove("vm-b"), Ok(true));
        let (token, _) = machines
            .sign_in(&assertion("vm-a", "one", 1_000), 1_000)
            .expect("token");

        let mut restarted = owned(file.clone());
        assert_eq!(
            restarted.list(),
            &BTreeMap::from([("vm-a".to_owned(), machine(&["openai"]))])
        );
        assert!(restarted.authorize(&token, "openai", 1_001).is_err());
        restarted
            .sign_in(&assertion("vm-a", "two", 1_001), 1_001)
            .expect("signs in again");

        std::fs::write(&file, "damaged").expect("write");
        assert!(Machines::open(AUDIENCE.into(), BTreeMap::new(), file.clone()).is_err());
        assert_eq!(std::fs::read(&file).expect("read"), b"damaged");
    }

    #[test]
    fn a_registration_that_cannot_be_saved_does_not_take_effect() {
        let directory = tempfile::tempdir().expect("directory");
        let blocked = directory.path().join("file");
        std::fs::write(&blocked, "").expect("write");
        let mut machines = Machines::new(AUDIENCE.into());
        machines.file = Some(blocked.join("machines.json"));
        assert!(machines.register("vm-a", machine(&["openai"])).is_err());
        assert!(machines.list().is_empty());
    }

    #[test]
    fn a_removal_that_cannot_be_saved_is_reported_until_it_is_saved() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("broker/machines.json");
        let mut machines = owned(file.clone());
        for id in ["vm-a", "vm-b"] {
            machines
                .register(id, machine(&["openai"]))
                .expect("register");
        }
        let (token, _) = machines
            .sign_in(&assertion("vm-a", "one", 1_000), 1_000)
            .expect("token");
        // A directory in the place of the staged file makes saving fail.
        let staged = file.with_extension("new");
        std::fs::create_dir(&staged).expect("block");
        for _ in 0..2 {
            assert_eq!(machines.remove("vm-a"), Err("registry_not_saved"));
            assert!(machines.authorize(&token, "openai", 1_001).is_err());
            assert!(!machines.list().contains_key("vm-a"));
        }
        assert_eq!(machines.remove("vm-c"), Ok(false), "never registered");
        std::fs::remove_dir(&staged).expect("unblock");
        assert_eq!(machines.remove("vm-a"), Ok(true));
        assert_eq!(machines.remove("vm-a"), Ok(false), "saved");
        let restarted = owned(file);
        assert_eq!(restarted.list().keys().collect::<Vec<_>>(), ["vm-b"]);
    }

    #[test]
    fn a_list_too_large_to_read_is_not_written() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("machines.json");
        let names = (0..MAXIMUM_CREDENTIALS_PER_MACHINE).map(|index| format!("{index:0>128}"));
        let mut large = machine(&[]);
        large.credentials = names.collect();
        let mut list = BTreeMap::new();
        write_registry(&file, &list).expect("an empty list");
        for index in 0..MAXIMUM_MACHINES {
            list.insert(format!("vm-{index}"), large.clone());
        }
        write_registry(&file, &list).expect_err("too large");
        assert_eq!(read_registry(&file), Ok(BTreeMap::new()), "left as it was");
        // Whatever is written can be read.
        while write_registry(&file, &list).is_err() {
            for _ in 0..64 {
                list.pop_last();
            }
        }
        assert_eq!(read_registry(&file), Ok(list));
    }

    #[test]
    fn only_an_owner_administers_and_no_machine_can_take_its_name() {
        let directory = tempfile::tempdir().expect("directory");
        let mut machines = owned(directory.path().join("machines.json"));
        assert!(machines.register("laptop", machine(&["openai"])).is_err());
        machines
            .register("vm-a", machine(&["openai"]))
            .expect("register");
        let (owner, _) = machines
            .sign_in(&assertion("laptop", "one", 1_000), 1_000)
            .expect("owner");
        let (vm, _) = machines
            .sign_in(&assertion("vm-a", "one", 1_000), 1_000)
            .expect("machine");
        assert_eq!(machines.authorize_owner(&owner, 1_000), Ok(()));
        assert_eq!(machines.authorize_owner(&vm, 1_000), Err(Denied::Forbidden));
        assert_eq!(machines.authorize(&owner, "anything", 1_000), Ok("laptop"));
    }
}
