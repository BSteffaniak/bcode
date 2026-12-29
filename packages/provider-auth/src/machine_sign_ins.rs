//! The keys of Bcode's own providers, for machines.
//!
//! A plugin that registers providers serves `agent-sign-in` with this. It names nothing of its own:
//! the providers and how each signs in are what the plugin contributes anyway. On the machine
//! `bcode auth import --stdin` puts a key into the vault there. When new sessions here use the key with
//! the model that Bcode remembers, that choice goes along, as nothing else would select a model there.
use crate::{
    ResolvedAuthProfile, enrollment, lifecycle::AuthVaultLifecycle, resolve_auth_provider_profile,
};
use bcode_config::{
    BcodeConfig, RuntimeAuthSubscriptions,
    preferences::StartupSource,
    startup::{self, StartupSelection},
};
use bcode_machine_models::{
    PlacedFile,
    agent::{
        FoundSignIn, FoundSignIns, PackRequest, PackedSignIn, SignInOffer, SignInState, SignInWay,
    },
};
use bcode_provider_auth_models::{
    AuthMethodContribution, AuthProviderContribution, AuthProviderPurpose,
};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeSet, fmt::Write as _, path::Path};
use zeroize::Zeroizing;

/// Goes before the name of a profile, so that it is not taken for the sign-in of an agent.
const PREFIX: &str = "bcode-";
/// The file with the key.
const KEY: &str = "key";
/// The remembered choice of a model, and where Bcode on a machine has its own.
const CHOICE: PlacedFile<'_> = PlacedFile {
    name: "startup.toml",
    target: "${BCODE_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/bcode}/startup.toml",
    identity: None,
};

/// The sign-ins of the providers that one plugin registers.
#[derive(Clone, Copy, Debug)]
pub struct ProviderSignIns<'a> {
    /// The plugin.
    pub plugin_id: &'a str,
    /// What it contributes.
    pub providers: &'a [AuthProviderContribution],
}

/// Where profiles are looked up.
struct Profiles {
    config: BcodeConfig,
    runtime: RuntimeAuthSubscriptions,
}

/// A profile whose provider signs in with one key.
struct Key<'a> {
    resolved: ResolvedAuthProfile,
    method: &'a AuthMethodContribution,
    credential: &'a str,
}

impl Key<'_> {
    /// `None` when nothing is saved in the profile.
    fn read(&self) -> Result<Option<Zeroizing<String>>, String> {
        let owner = &self.resolved.owner_plugin_id;
        let provider = &self.resolved.provider_id;
        let failed = |_| "the vault cannot be read".to_owned();
        let vault = AuthVaultLifecycle::new(&self.resolved, provider, owner, self.method);
        let vault = vault.map_err(failed)?;
        let status = vault.inspect().map_err(failed)?;
        if !status.present_credentials.contains(self.credential) {
            return Ok(None);
        }
        let mut saved = vault.read().map_err(failed)?;
        Ok(saved.remove(self.credential).map(Zeroizing::new))
    }
}

impl Profiles {
    fn load() -> Result<Self, String> {
        let failed = |_| "the settings of accounts cannot be read".to_owned();
        Ok(Self {
            config: bcode_config::load_config().map_err(failed)?,
            runtime: bcode_config::try_load_runtime_auth_subscriptions().map_err(failed)?,
        })
    }

    /// The remembered choice, when new sessions here use it with this profile.
    fn choice(&self, plugin: &str, profile: &str) -> Option<&StartupSelection> {
        let choice = self.config.startup_snapshot.as_deref();
        choice.filter(|choice| {
            self.config.startup_source == StartupSource::Legacy
                && choice.provider_plugin_id == plugin
                && choice.auth_profile.as_deref() == Some(profile)
        })
    }

    /// The names of the profiles of a provider.
    fn of(&self, provider: &str, plugin: &str) -> BTreeSet<&String> {
        let declared = self.config.auth.profiles.iter();
        let declared = declared.filter(|(_, one)| one.provider_id.as_deref() == Some(provider));
        let runtime = self.runtime.profiles.iter();
        let runtime =
            runtime.filter(|(_, one)| one.provider_id == provider && one.owner_plugin_id == plugin);
        let runtime = runtime.map(|(name, _)| name);
        declared.map(|(name, _)| name).chain(runtime).collect()
    }
}

/// The only credential of a method that asks for one key.
fn only_key(method: &AuthMethodContribution) -> Option<&str> {
    match method {
        AuthMethodContribution::SecretFields { fields, .. } => match &fields[..] {
            [field] => Some(&field.credential_id),
            _ => None,
        },
        AuthMethodContribution::Interactive { .. } => None,
    }
}

/// Whether a shell takes this for one word that is no option.
fn is_plain(text: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    !text.is_empty() && !text.starts_with('-') && text.bytes().all(plain)
}

/// The name of the sign-in of a profile, for one that can have a name on every computer.
fn name_of(profile: &str) -> Option<String> {
    let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
    (!profile.is_empty() && profile.bytes().all(plain)).then(|| format!("{PREFIX}{profile}"))
}

/// Signing in makes a profile with the provider's name, unless another one is named.
fn login_command(id: &str, profile: &str) -> String {
    if profile == id {
        format!("bcode auth login {id}")
    } else {
        format!("bcode auth login {id} --profile {profile}")
    }
}

impl ProviderSignIns<'_> {
    /// The sign-ins of this computer. It asks no service.
    ///
    /// # Errors
    /// When the settings cannot be read.
    pub fn find(&self) -> Result<FoundSignIns, String> {
        Ok(self.find_in(&Profiles::load()?))
    }

    fn find_in(&self, profiles: &Profiles) -> FoundSignIns {
        let mut sign_ins = Vec::new();
        let providers = self.providers.iter();
        for provider in providers.filter(|one| one.purpose == AuthProviderPurpose::Bcode) {
            let id = &provider.provider_id;
            let names = profiles.of(id, self.plugin_id);
            // Signing in makes a profile of this name.
            let first = names.is_empty().then_some(id);
            for profile in first.into_iter().chain(names) {
                sign_ins.extend(self.found(profiles, provider, profile));
            }
        }
        FoundSignIns { sign_ins }
    }

    fn resolve(
        &self,
        profiles: &Profiles,
        provider: &AuthProviderContribution,
        profile: &str,
    ) -> Option<ResolvedAuthProfile> {
        let (config, runtime) = (&profiles.config, &profiles.runtime);
        let id = &provider.provider_id;
        resolve_auth_provider_profile(config, id, self.plugin_id, Some(profile), runtime).ok()
    }

    fn found(
        &self,
        profiles: &Profiles,
        provider: &AuthProviderContribution,
        profile: &str,
    ) -> Option<FoundSignIn> {
        let id = &provider.provider_id;
        let title = &provider.display_name;
        let mut found = FoundSignIn {
            name: name_of(profile)?,
            title: format!("{title} in Bcode"),
            harnesses: Vec::new(),
            state: SignInState::SignedOut,
            reason: None,
            account: None,
            ends_at: None,
            fingerprint: None,
            sign_in: Some(login_command(id, profile)),
            sign_in_there: None,
            ways: Vec::new(),
        };
        let Some(resolved) = self.resolve(profiles, provider, profile) else {
            return Some(found);
        };
        let scheme = resolved.profile.scheme.as_deref();
        let method = (provider.methods.iter()).find(|one| Some(one.method_id()) == scheme)?;
        let Some(credential) = only_key(method) else {
            return self.renewed(found, &resolved, method);
        };
        let key = Key {
            resolved,
            method,
            credential,
        };
        match key.read() {
            Ok(Some(key)) => {
                found.state = SignInState::SignedIn;
                found.title = format!("{title} key of Bcode");
                let mut mark = fingerprint(&key);
                // A machine that has another choice from here gets this one.
                if let Some(choice) = profiles.choice(self.plugin_id, profile) {
                    mark.push_str(&fingerprint(&format!("{choice:?}")));
                }
                found.fingerprint = Some(mark);
                found.ways.push(SignInOffer {
                    way: SignInWay::Copy,
                    risk: Some(format!(
                        "Whoever gets the key can use it until you delete it at {title}"
                    )),
                    exclusive: false,
                    missing: None,
                    fix: None,
                    credential: None,
                });
            }
            Ok(None) => {}
            Err(error) => {
                found.state = SignInState::Unknown;
                found.reason = Some(error);
            }
        }
        Some(found)
    }

    /// One that is renewed with every use. Another computer cannot use it too.
    fn renewed(
        &self,
        mut found: FoundSignIn,
        resolved: &ResolvedAuthProfile,
        method: &AuthMethodContribution,
    ) -> Option<FoundSignIn> {
        let id = &resolved.provider_id;
        let vault = AuthVaultLifecycle::new(resolved, id, self.plugin_id, method).ok()?;
        found.state = match vault.inspect() {
            Ok(status) if status.present_credentials.is_empty() => SignInState::SignedOut,
            Ok(_) => SignInState::SignedIn,
            Err(_) => SignInState::Unknown,
        };
        found.reason =
            Some("it is renewed where it is used, so it works on one computer only".to_owned());
        found.sign_in_there = Some(format!("bcode auth login {id}"));
        Some(found)
    }

    /// Write a key into the directory of the request.
    ///
    /// # Errors
    /// When there is no such key, or it cannot be written.
    pub fn pack(&self, request: &PackRequest) -> Result<PackedSignIn, String> {
        self.pack_from(&Profiles::load()?, request)
    }

    fn pack_from(
        &self,
        profiles: &Profiles,
        request: &PackRequest,
    ) -> Result<PackedSignIn, String> {
        let missing = || "there is no such key on this computer".to_owned();
        if request.way != SignInWay::Copy {
            return Err("a key can only be copied".to_owned());
        }
        let profile = request.name.strip_prefix(PREFIX).ok_or_else(missing)?;
        let (provider, resolved) = (self.providers.iter())
            .filter(|one| one.purpose == AuthProviderPurpose::Bcode)
            .filter(|one| {
                let names = profiles.of(&one.provider_id, self.plugin_id);
                names.iter().any(|name| *name == profile)
            })
            .find_map(|one| Some((one, self.resolve(profiles, one, profile)?)))
            .ok_or_else(missing)?;
        let scheme = resolved.profile.scheme.as_deref();
        let method = (provider.methods.iter())
            .find(|one| Some(one.method_id()) == scheme)
            .ok_or_else(missing)?;
        let credential = only_key(method).ok_or_else(missing)?;
        let words = [
            &provider.provider_id,
            method.method_id(),
            credential,
            profile,
        ];
        if !words.into_iter().all(is_plain) {
            return Err("the key has an unexpected name".to_owned());
        }
        let key = Key {
            resolved,
            method,
            credential,
        };
        let key = key.read()?.ok_or_else(missing)?;
        std::fs::write(Path::new(&request.directory).join(KEY), key.as_bytes())
            .map_err(|_| "the key could not be written into a private file".to_owned())?;
        let import = format!(
            "bcode auth import {} --method {} --credential {credential} --profile {profile} --stdin",
            provider.provider_id,
            method.method_id()
        );
        let file = format!("\"$SIGN_IN_DIRECTORY/{KEY}\"");
        let (mut chosen, mut unchosen) = (String::new(), String::new());
        if let Some(choice) = profiles.choice(self.plugin_id, profile) {
            startup::save_to(&Path::new(&request.directory).join(CHOICE.name), choice)
                .map_err(|_| "the choice of a model could not be written".to_owned())?;
            // A choice that was made there stays, and is none of this sign-in. The key is of use without.
            let apart = |script: &str| {
                format!("(\n{script}\n)\nchosen=$?\nrm -f \"$SIGN_IN_DIRECTORY/kept\"\n")
            };
            chosen = format!(
                "{}[ $chosen = 0 ] || echo 'the choice of a model could not be placed' >&2\n",
                apart(&CHOICE.place())
            );
            unchosen = format!("{}[ $chosen = 0 ] || exit 1\n", apart(&CHOICE.remove()));
        }
        Ok(PackedSignIn {
            place: format!(
                "bcode auth import --help 2>/dev/null | grep -q -e --stdin || {{ \
                 echo 'Bcode there is too old to take a key; update it with bcode machine setup' >&2; \
                 exit 1; }}\n{import} <{file} || exit 1\n{chosen}"
            ),
            remove: format!("{unchosen}[ -e {file} ] || exit 0\n{import} --undo <{file}\n"),
            check: None,
            renew_by: None,
        })
    }
}

fn fingerprint(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let digest = digest.iter().take(4);
    digest.fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// What became of a key that was given.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Given {
    /// It is saved now.
    Saved,
    /// It was there already.
    Same,
    /// There is another one, which stays.
    Other,
}

/// Save a key that nobody reviews here, because the user allowed it where it comes from. One that is
/// there already stays.
///
/// # Errors
/// When the method takes no key, or the vault or the profile's metadata cannot be written.
pub fn save(
    plan: &enrollment::EnrollmentPlan,
    method: &AuthMethodContribution,
    key: &str,
) -> Result<Given, String> {
    let resolved = &plan.prepared.resolved;
    let credential = only_key(method).ok_or("this method does not sign in with one key")?;
    let one = Key {
        resolved: resolved.clone(),
        method,
        credential,
    };
    if let Some(there) = one.read()? {
        return Ok(if *there == key {
            Given::Same
        } else {
            Given::Other
        });
    }
    let (provider, owner) = (&resolved.provider_id, &resolved.owner_plugin_id);
    let vault = AuthVaultLifecycle::new(resolved, provider, owner, method);
    let vault = vault.map_err(|error| error.to_string())?;
    vault
        .import_new([(credential.to_owned(), key.to_owned())].into())
        .map_err(|error| error.to_string())?;
    enrollment::complete(plan).map_err(|error| error.to_string())?;
    Ok(Given::Saved)
}

/// Take back a key that [`save`] saved. Another one stays. Returns whether it was there.
///
/// # Errors
/// When the vault or the profile's metadata cannot be read or written.
pub fn take_back(
    resolved: &ResolvedAuthProfile,
    method: &AuthMethodContribution,
    key: &str,
) -> Result<bool, String> {
    let credential = only_key(method).ok_or("this method does not sign in with one key")?;
    let one = Key {
        resolved: resolved.clone(),
        method,
        credential,
    };
    if one.read()?.is_none_or(|there| *there != key) {
        return Ok(false);
    }
    let (provider, owner) = (&resolved.provider_id, &resolved.owner_plugin_id);
    let vault = AuthVaultLifecycle::new(resolved, provider, owner, method);
    let vault = vault.map_err(|error| error.to_string())?;
    vault.delete().map_err(|error| error.to_string())?;
    bcode_config::remove_runtime_auth_profile(&resolved.profile_name, owner)
        .map_err(|error| error.to_string())?;
    Ok(true)
}

#[cfg(all(test, not(feature = "custody-simulation")))]
mod tests {
    use super::*;
    use bcode_config::{AuthCredentialMapping, RuntimeAuthProfile};
    use bcode_provider_auth_models::{
        AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthCredentialStorage, AuthSecretField,
        AuthSecretValidation,
    };

    const PLUGIN: &str = "some.plugin";
    const SECRET: &str = "sk-secret-0123456789";

    fn provider() -> AuthProviderContribution {
        AuthProviderContribution {
            schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
            provider_id: "some".to_owned(),
            display_name: "Some Models".to_owned(),
            purpose: AuthProviderPurpose::Bcode,
            external_sources: Vec::new(),
            methods: vec![
                AuthMethodContribution::SecretFields {
                    method_id: "api_key".to_owned(),
                    display_name: "API key".to_owned(),
                    fields: vec![AuthSecretField {
                        credential_id: "api_key".to_owned(),
                        storage_key: "SOME_KEY".to_owned(),
                        prompt: "Key".to_owned(),
                        optional: false,
                        validation: AuthSecretValidation::default(),
                        discovery_sources: Vec::new(),
                        invocation_env: Vec::new(),
                    }],
                    supports_verification: false,
                    supports_revocation: false,
                },
                AuthMethodContribution::Interactive {
                    method_id: "browser".to_owned(),
                    display_name: "Browser".to_owned(),
                    credentials: vec![AuthCredentialStorage {
                        credential_id: "refresh_token".to_owned(),
                        storage_key: "SOME_REFRESH".to_owned(),
                    }],
                    supports_revocation: false,
                },
            ],
        }
    }

    fn profile(vault: &Path, scheme: &str, credential: &str, key: &str) -> RuntimeAuthProfile {
        let mapping = AuthCredentialMapping {
            env: None,
            key: Some(key.to_owned()),
        };
        RuntimeAuthProfile {
            provider_id: "some".to_owned(),
            owner_plugin_id: PLUGIN.to_owned(),
            backend: "sshenv".to_owned(),
            scheme: scheme.to_owned(),
            storage_profile: scheme.to_owned(),
            vault: vault.to_owned(),
            map: [(credential.to_owned(), mapping)].into(),
            device_seal: None,
        }
    }

    #[test]
    fn a_key_is_offered_without_being_shown_and_packed_into_the_private_directory() {
        let directory = tempfile::tempdir().expect("directory");
        let vault = directory.path().join("vault");
        let providers = [provider()];
        let sign_ins = ProviderSignIns {
            plugin_id: PLUGIN,
            providers: &providers,
        };
        let mut profiles = Profiles {
            config: BcodeConfig::default(),
            runtime: RuntimeAuthSubscriptions::default(),
        };
        // Nobody is signed in, and the command is told.
        let [none] = &sign_ins.find_in(&profiles).sign_ins[..] else {
            panic!("one sign-in for a provider without a profile");
        };
        assert_eq!(none.state, SignInState::SignedOut);
        assert_eq!(none.name, "bcode-some");
        assert!(none.sign_in.is_some() && none.ways.is_empty());

        let runtime = &mut profiles.runtime.profiles;
        let key = profile(&vault, "api_key", "api_key", "SOME_KEY");
        runtime.insert("work".to_owned(), key);
        let own = profile(&vault, "browser", "refresh_token", "SOME_REFRESH");
        runtime.insert("own".to_owned(), own);
        // Another plugin's profile is not told by this one.
        let mut other = profile(&vault, "api_key", "api_key", "SOME_KEY");
        other.owner_plugin_id = "another.plugin".to_owned();
        runtime.insert("theirs".to_owned(), other);
        for (name, method, credential) in [("work", 0, "api_key"), ("own", 1, "refresh_token")] {
            let resolved = sign_ins.resolve(&profiles, &providers[0], name);
            let resolved = resolved.expect("profile");
            let method = &providers[0].methods[method];
            let vault = AuthVaultLifecycle::new(&resolved, "some", PLUGIN, method);
            let vault = vault.expect("vault");
            let value = [(credential.to_owned(), SECRET.to_owned())].into();
            vault.upsert(value).expect("saved");
        }
        let found = sign_ins.find_in(&profiles).sign_ins;
        let names: Vec<_> = found.iter().map(|one| &*one.name).collect();
        assert_eq!(names, ["bcode-own", "bcode-work"]);
        let [own, work] = &found[..] else {
            panic!("{found:?}");
        };
        // What renews itself is not for two computers.
        assert_eq!(own.state, SignInState::SignedIn);
        assert!(own.ways.is_empty() && own.reason.is_some());
        assert_eq!(work.state, SignInState::SignedIn);
        assert_eq!(work.ways[0].way, SignInWay::Copy);
        let text = serde_json::to_string(&found).expect("json");
        assert!(!text.contains(SECRET));

        let pack = tempfile::tempdir().expect("directory");
        let request = |name: &str, way| PackRequest {
            name: name.to_owned(),
            way,
            directory: pack.path().display().to_string(),
            broker: None,
        };
        let packed = sign_ins.pack_from(&profiles, &request("bcode-work", SignInWay::Copy));
        let packed = packed.expect("packed");
        let key = std::fs::read_to_string(pack.path().join(KEY));
        assert_eq!(key.expect("key"), SECRET);
        assert!(!format!("{packed:?}").contains(SECRET));
        assert!(!pack.path().join(CHOICE.name).exists());
        for (name, way) in [
            ("bcode-own", SignInWay::Copy),
            ("bcode-theirs", SignInWay::Copy),
            ("work", SignInWay::Copy),
            ("bcode-work", SignInWay::Token),
        ] {
            assert!(sign_ins.pack_from(&profiles, &request(name, way)).is_err());
        }
    }

    /// Run one of the scripts as a machine does, whose Bcode takes every key.
    #[cfg(unix)]
    fn run(home: &Path, pack: &Path, script: &str) {
        let script = format!("bcode() {{ echo --stdin; cat >/dev/null; }}\n{script}");
        let status = std::process::Command::new("sh")
            .args(["-c", &script])
            .env_remove("BCODE_STATE_DIR")
            .env_remove("XDG_STATE_HOME")
            .env("HOME", home)
            .env("SIGN_IN_DIRECTORY", pack)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status();
        assert!(status.expect("shell").success(), "{script}");
    }

    #[cfg(unix)]
    #[test]
    fn the_model_that_is_chosen_with_a_key_goes_along_unless_the_machine_has_a_choice() {
        let directory = tempfile::tempdir().expect("directory");
        let providers = [provider()];
        let sign_ins = ProviderSignIns {
            plugin_id: PLUGIN,
            providers: &providers,
        };
        let key = profile(
            &directory.path().join("vault"),
            "api_key",
            "api_key",
            "SOME_KEY",
        );
        let mut profiles = Profiles {
            config: BcodeConfig::default(),
            runtime: RuntimeAuthSubscriptions::default(),
        };
        profiles.runtime.profiles.insert("work".to_owned(), key);
        let resolved = sign_ins.resolve(&profiles, &providers[0], "work");
        let resolved = resolved.expect("profile");
        let vault = AuthVaultLifecycle::new(&resolved, "some", PLUGIN, &providers[0].methods[0]);
        let value = [("api_key".to_owned(), SECRET.to_owned())].into();
        vault.expect("vault").upsert(value).expect("saved");

        let choose = |profiles: &mut Profiles, model: &str, account: &str| {
            let choice = StartupSelection {
                auth_profile: Some(account.to_owned()),
                ..StartupSelection::new(PLUGIN, model)
            };
            profiles.config.startup_source = StartupSource::Legacy;
            profiles.config.startup_snapshot = Some(Box::new(choice));
        };
        let mark = |profiles: &Profiles| sign_ins.find_in(profiles).sign_ins[0].fingerprint.clone();
        let pack = |profiles: &Profiles, name: &str| {
            let to = directory.path().join(name);
            std::fs::create_dir_all(&to).expect("directory");
            let request = PackRequest {
                name: "bcode-work".to_owned(),
                way: SignInWay::Copy,
                directory: to.display().to_string(),
                broker: None,
            };
            let packed = sign_ins.pack_from(profiles, &request).expect("packed");
            (to, packed)
        };
        let without = mark(&profiles);
        choose(&mut profiles, "large", "another");
        assert_eq!(mark(&profiles), without, "it is used with another account");
        assert!(!pack(&profiles, "none").0.join(CHOICE.name).exists());

        choose(&mut profiles, "large", "work");
        let first = mark(&profiles);
        assert_ne!(first, without);
        let home = directory.path().join("home");
        let there = home.join(".local/state/bcode/startup.toml");
        let chosen = || {
            startup::load_from(&there)
                .expect("read")
                .map(|it| it.model_id)
        };
        let (large, packed) = pack(&profiles, "large");
        run(&home, &large, &packed.place);
        assert_eq!(chosen().as_deref(), Some("large"));

        // One that changed here takes the place of the one from here.
        choose(&mut profiles, "small", "work");
        assert_ne!(mark(&profiles), first);
        run(&home, &large, &packed.remove);
        let (small, packed) = pack(&profiles, "small");
        run(&home, &small, &packed.place);
        assert_eq!(chosen().as_deref(), Some("small"));

        // One that was made there stays, and is told as nobody's sign-in.
        startup::save_to(&there, &StartupSelection::new("other.plugin", "own")).expect("saved");
        for (pack, script) in [
            (&small, &packed.remove),
            (&large, &packed.place),
            (&large, &packed.remove),
        ] {
            run(&home, pack, script);
            assert_eq!(chosen().as_deref(), Some("own"));
            assert!(!pack.join("kept").exists());
        }

        // What the configuration selects goes with the configuration.
        profiles.config.startup_source = StartupSource::Configured;
        assert_eq!(mark(&profiles), without);
    }
}
