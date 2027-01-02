//! `[plugins.config."bcode.machines"]`. Every setting is optional.
//!
//! The same settings can be given for all machines, for those of one provider and for one profile.
//! Each level is merged over the one before it.
use crate::{
    claude::ClaudeSignIn,
    placement::config::{NeedConfig, PlacementConfig},
    sign_ins::rules::{ALL, Rule},
};
use bcode_config::{BcodeConfig, ConfigLoadOverrides};
use clap::Args;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};
use toml::{Table, Value};

const PLUGIN_ID: &str = "bcode.machines";
/// What a machine gets from this computer. `inherit = false` clears these of every earlier level.
const SHARED: [&str; 10] = [
    "claude",
    "config",
    "credentials",
    "files",
    "git",
    "git_author",
    "github",
    "instructions",
    "setup",
    "sign_ins",
];
/// Those of them that say how it signs in to the usual services.
const SIGN_INS: [&str; 3] = ["claude", "github", "sign_ins"];
/// Lists that every level adds to, the later ones after the earlier.
const ADDED: [&str; 2] = ["config", "instructions"];

/// The settings of one machine.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MachinesConfig {
    /// Provider for new machines. Without it and `target`, one is chosen among those that are ready.
    pub provider: Option<String>,
    /// Target or group of `placement` for new machines, in place of a provider.
    pub target: Option<String>,
    /// What the work needs of a machine.
    pub need: NeedConfig,
    /// Name of the machine new ones copy, unless told otherwise.
    pub copy_of: Option<String>,
    /// Provider's name for the size of new machines.
    pub size: Option<String>,
    /// Provider's name for what new machines are part of, such as a repository.
    pub project: Option<String>,
    /// Hours until a machine stops by itself.
    pub hours: Option<f64>,
    /// Bcode program or release archive for machines that come without one, in place of the
    /// published release.
    pub bcode: Option<PathBuf>,
    /// Whether a machine gets what this computer has: its Bcode configuration, Git name and
    /// sign-ins. With `false` a machine only gets what these settings name.
    pub inherit: Option<bool>,
    /// Bcode configuration files to merge over the user's own, in order.
    pub config: Vec<PathBuf>,
    /// Files whose text every agent on the machine is given, in order.
    pub instructions: Vec<PathBuf>,
    /// Which agent works on tasks.
    pub agent: AgentConfig,
    /// Whether that agent was chosen for such a machine. The general choice is not meant for a
    /// computer that the user already had, on which nothing is installed for it.
    #[serde(skip)]
    pub agent_is_meant: bool,
    /// Files and directories to copy, relative to the home directory.
    pub files: Vec<String>,
    /// Who commits made there are from, where that differs from here.
    pub git: GitConfig,
    /// Whether commits made there carry a name and email at all.
    pub git_author: Option<bool>,
    /// What Git and `gh` sign in to GitHub with. A safe one that exists is used otherwise.
    pub github: Option<GithubSignIn>,
    /// What Claude Code signs in with. A saved subscription token comes before the broker otherwise.
    pub claude: Option<ClaudeSignIn>,
    /// How machines may use this computer's sign-ins, by their names. `*` is for all.
    pub sign_ins: BTreeMap<String, Rule>,
    /// Other credentials, by name.
    pub credentials: BTreeMap<String, CredentialConfig>,
    /// Local script to run on each new machine, after the rest of its setup and before its layers.
    pub setup: Option<PathBuf>,
    /// Gives each new machine its own access to the owner's auth broker.
    pub broker: Option<BrokerConfig>,
    /// Whether it gets the usual sign-ins though it gets nothing else that is not set for it.
    #[serde(skip)]
    pub signs_in: bool,
    /// Whether it saves its work to the store for another machine. One that keeps nothing once it
    /// is off does so otherwise, and one that its service may take back when there is a store.
    pub save_work: Option<bool>,
    /// Whether work that is in progress when such a machine ends moves on to a new one by itself.
    pub auto_continue: Option<bool>,
    /// Whether a machine stops while every agent there waits for a usage limit, and starts again
    /// after the reset. They do without this.
    pub stop_for_limits: Option<bool>,
    /// Minutes without use after which a machine stops, or 0 for never. It starts again when it is
    /// used.
    pub idle_minutes: Option<u64>,
    /// Minutes after which a command that still runs on a machine does not count as use any more. It
    /// always does without this, or with 0.
    pub command_minutes: Option<u64>,
    /// Whether a new task may use a machine of its project that is there already and idle. It does
    /// without this.
    pub reuse: Option<bool>,
    /// The names of the computers of a provider that nobody but the user can get at, where the provider
    /// cannot tell. Only the settings of a provider have these.
    pub private: BTreeSet<String>,
    /// Whether a machine that keeps nothing once it is off is deleted meanwhile, after its work was
    /// saved. They are not without this, since not everything on them is saved.
    pub delete_for_limits: Option<bool>,
    /// What happens when a machine has too little memory or disk. Bcode asks without this.
    pub size_up: Option<SizeUp>,
    /// GB of memory that a machine may get by itself with `size_up = "automatic"`.
    pub size_up_memory_gb: Option<f64>,
    /// What an hour of it may then cost, in the unit of its provider.
    pub size_up_hourly: Option<f64>,
    /// How a command runs there that begins with the state of a folder here.
    pub run: RunConfig,
    /// What happens on a new machine with a layer that was finished before its script changed.
    pub outdated_layers: Outdated,
}

/// What happens with a layer that a machine has as it was before its script, or one that it needs, changed.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Outdated {
    /// It is used as it is.
    #[default]
    Keep,
    /// The machine is ready only once it is up to date.
    Wait,
}

/// How commands run on machines that begin with the state of a folder of this computer.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RunConfig {
    /// What to do when the machine cannot be reached.
    pub unreachable: Unreachable,
    /// Minutes to wait for it, or 0 for as long as it takes.
    pub wait_minutes: u64,
    /// What becomes of the files that a command changes there.
    pub changed: Changes,
    /// Files that Git ignores or that look like secrets and are sent all the same, as patterns of Git.
    pub also: Vec<String>,
}

/// What becomes of a command whose machine cannot be reached.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Unreachable {
    #[default]
    Wait,
    Fail,
    /// It runs on this computer.
    Here,
}

/// What becomes of files that a command changed on a machine.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Changes {
    /// They are named, and come here only when that was asked for.
    #[default]
    Ask,
    /// They come here, unless a file changed here meanwhile.
    Always,
    /// Nobody looks for them.
    Never,
}

/// Whether a machine gets a larger size when memory or disk is the limit.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SizeUp {
    /// By itself when that costs no more. Otherwise the user is asked.
    #[default]
    Ask,
    /// By itself also when it costs more, up to `size_up_memory_gb` and `size_up_hourly`. One of these
    /// has to be there. The user is asked beyond them.
    Automatic,
    /// Never, and nobody is asked. It is still told that something is short.
    Off,
}

impl MachinesConfig {
    /// Whether the machine gets what this computer has.
    pub fn inherits(&self) -> bool {
        self.inherit != Some(false)
    }

    /// Whether the machine gets what this computer is signed in with, as the rules say.
    pub fn signs_in(&self) -> bool {
        self.signs_in || self.inherits()
    }
}

/// The agent that works on the tasks a machine is given, and where it begins.
#[derive(Args, Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// The harness whose agent works on tasks, such as an installed tool's name. `none` is Bcode's
    /// own agent.
    #[arg(long, value_name = "NAME")]
    pub harness: Option<String>,
    /// The model of that agent.
    #[arg(long)]
    pub model: Option<String>,
    /// The plugin that provides the model to Bcode's own agent.
    #[arg(skip)]
    pub provider: Option<String>,
    /// The directory on the machine that it works in [default: as chosen with `create`, else as
    /// configured, else the home directory].
    #[arg(long, value_name = "DIR")]
    pub directory: Option<String>,
}

impl AgentConfig {
    /// The harness, unless it is Bcode's own agent.
    pub fn harness(&self) -> Option<&str> {
        self.harness.as_deref().filter(|harness| *harness != "none")
    }

    /// This choice with a later one over it. Another harness has other models.
    #[must_use]
    pub fn with(self, later: Self) -> Self {
        let same = later.harness.as_deref().is_none_or(|harness| {
            let harness = (harness != "none").then_some(harness);
            harness == self.harness()
        });
        Self {
            harness: later.harness.or(self.harness),
            model: later.model.or_else(|| self.model.filter(|_| same)),
            provider: later.provider.or_else(|| self.provider.filter(|_| same)),
            directory: later.directory.or(self.directory),
        }
    }
}

/// The author of commits.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitConfig {
    pub name: Option<String>,
    pub email: Option<String>,
}

/// What Git and `gh` use for GitHub on a machine.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum GithubSignIn {
    /// The sign-in saved by `bcode machine github-login`, which is only for machines.
    Machine,
    /// This computer's own `gh` sign-in, with everything it may do.
    Host,
    /// The broker's GitHub credential.
    Broker,
    /// Nothing.
    None,
}

/// One credential: where it comes from here, and where it goes there.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialConfig {
    /// Whether machines get it. A later level can turn one off.
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub from: CredentialSource,
    #[serde(default)]
    pub to: CredentialTarget,
}

const fn enabled() -> bool {
    true
}

/// Where a credential comes from: exactly one of these.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CredentialSource {
    /// Shell command line that prints it.
    pub command: Option<String>,
    /// Environment variable that holds it.
    pub env: Option<String>,
    /// File that holds it.
    pub file: Option<PathBuf>,
}

impl CredentialSource {
    /// Whether it names any.
    pub const fn is_given(&self) -> bool {
        self.command.is_some() || self.env.is_some() || self.file.is_some()
    }
}

/// Where a credential goes: at least one of `env`, `file` and `git`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CredentialTarget {
    /// Environment variable of login shells and what they start.
    pub env: Option<String>,
    /// File in the home directory.
    pub file: Option<String>,
    /// Host that Git uses it for, over HTTPS.
    pub git: Option<String>,
    /// User name that goes with `git`.
    pub username: Option<String>,
}

/// A script that leaves something useful on a machine: either `run` or `script`, or a checkout.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayerConfig {
    /// Layers that have to be there first.
    pub needs: Vec<String>,
    /// The only processors it works on, such as `x86_64` or `aarch64`. Any otherwise.
    pub architecture: Option<String>,
    /// Git repository to clone into the home directory, or to update there. The script runs in it.
    pub repository: Option<String>,
    /// Exact commit for an explicit `--again` build, not a pin for consumers of its pack.
    pub rebuild_revision: Option<String>,
    /// Resolved non-secret external input, e.g. a toolchain release, for this build.
    pub build_input: Option<String>,
    /// The script itself.
    pub run: Option<String>,
    /// Local file that holds the script.
    pub script: Option<PathBuf>,
    /// Short script to run on every machine, also on one that has the layer from another: for what
    /// is outside the kept paths, such as packages of the system.
    pub always: Option<String>,
    /// Run after a build, in the same directory, before recording success. Not a build input.
    pub verify: Option<String>,
    /// Files and directories the script leaves, besides the checkout: relative to the home
    /// directory, or absolute. They may use the machine's environment variables.
    pub keeps: Vec<String>,
    /// Directories within the kept ones that a new machine can do without at first, given in the
    /// same way. Their entries arrive one by one when it is ready.
    pub later: Vec<String>,
    /// Parts of the kept directories to leave out, such as `target/tmp`. May hold `*`.
    pub exclude: Vec<String>,
    /// `outdated_layers` for this one alone.
    pub outdated: Option<Outdated>,
}

/// How new machines sign in.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerConfig {
    /// The broker's address, as the machine reaches it.
    pub url: String,
    /// The owner's device on this computer, which may register machines.
    pub owner_device: PathBuf,
    /// Credential for Claude Code.
    pub claude: Option<String>,
    /// Credential for Codex.
    pub codex: Option<String>,
    /// Credential for Git on github.com.
    pub github: Option<String>,
    /// Credentials for other sign-ins, by the names of those.
    #[serde(default)]
    pub credentials: BTreeMap<String, String>,
    /// Tokens each machine may use per UTC day.
    pub daily_tokens: Option<u64>,
    /// It is the one of `bcode broker`, whose plugin admits machines.
    #[serde(skip)]
    pub is_own: bool,
}

impl BrokerConfig {
    /// The one of `bcode broker`, of which nothing is used yet.
    pub const fn own(url: String) -> Self {
        Self {
            url,
            owner_device: PathBuf::new(),
            claude: None,
            codex: None,
            github: None,
            credentials: BTreeMap::new(),
            daily_tokens: None,
            is_own: true,
        }
    }

    /// Whether there is a credential for anything.
    pub fn names_any(&self) -> bool {
        let own = [&self.claude, &self.codex, &self.github];
        own.into_iter().any(Option::is_some) || !self.credentials.is_empty()
    }

    /// Whether it has a credential of this name.
    pub fn offers(&self, credential: &str) -> bool {
        let own = [&self.claude, &self.codex, &self.github];
        let mut all = own.into_iter().flatten().chain(self.credentials.values());
        all.any(|one| one == credential)
    }

    /// The broker's credential for a sign-in. Those that had a setting of their own keep it.
    pub fn credential(&self, sign_in: &str) -> Option<&str> {
        let own = match sign_in {
            "claude" => &self.claude,
            "codex" => &self.codex,
            "github" => &self.github,
            _ => &None,
        };
        let named = self.credentials.get(sign_in).or(own.as_ref());
        named.map(String::as_str)
    }
}

/// One kind of machine: its layers, and settings that differ from the general ones.
#[derive(Debug, Default)]
struct Profile {
    layers: Vec<String>,
    settings: Table,
}

/// All levels, before it is known which of them a machine has.
#[derive(Debug, Default)]
pub struct Settings {
    general: Table,
    providers: BTreeMap<String, Table>,
    profiles: BTreeMap<String, Profile>,
    /// Profile of new machines that are created without naming one.
    usual_profile: Option<String>,
    /// What profiles are made of, by name.
    pub layers: BTreeMap<String, LayerConfig>,
    /// Where prepared machines and saved work are kept. Needed only when several stores are ready.
    pub store: Option<String>,
    /// Where new machines may go, and what that may cost.
    pub placement: PlacementConfig,
}

/// The settings that choose a place, of which a level has one at most.
const PLACES: [&str; 2] = ["provider", "target"];

impl Settings {
    /// Read the user's settings. They decide what runs on machines that are signed in as the user
    /// and what is copied there, so nothing in a repository can set or change them.
    pub fn load() -> Result<Self, String> {
        Self::load_with(&overrides())
    }

    /// The same without what was given for this invocation alone.
    pub fn load_usual() -> Result<Self, String> {
        Self::load_with(&ConfigLoadOverrides::default())
    }

    fn load_with(overrides: &ConfigLoadOverrides) -> Result<Self, String> {
        let users = bcode_config::load_config_from_paths_with_overrides(
            &bcode_config::user_config_paths(),
            overrides,
        )
        .map_err(|error| error.to_string())?;
        Self::read(&users)
    }

    fn read(config: &BcodeConfig) -> Result<Self, String> {
        let settings = config.plugins.config.get(PLUGIN_ID).cloned();
        Self::parse(settings.unwrap_or_else(|| Value::Table(Table::new())))
            .map_err(|error| refused(&error))
    }

    /// Settings for a test, as the user would write them.
    #[cfg(test)]
    pub fn of(text: &str) -> Self {
        Self::parse(Value::Table(toml::from_str(text).expect("settings"))).expect("settings")
    }

    pub(crate) fn parse(settings: Value) -> Result<Self, String> {
        let mut general: Table = settings.try_into().map_err(|error| message(&error))?;
        let layers = take(&mut general, "layers")?;
        let usual_profile = take(&mut general, "profile")?;
        let store = take(&mut general, "store")?;
        let placement: PlacementConfig = take(&mut general, "placement")?;
        placement.check()?;
        let providers: BTreeMap<String, Table> = take(&mut general, "providers")?;
        let mut profiles = BTreeMap::new();
        for (name, mut settings) in take::<BTreeMap<String, Table>>(&mut general, "profiles")? {
            let layers = take(&mut settings, "layers")
                .map_err(|error| format!("the profile {name}: {error}"))?;
            profiles.insert(name, Profile { layers, settings });
        }
        // A mistake shows now, and not only once a machine uses that level.
        let check = |settings: &Table| {
            let settings = typed(settings)?;
            if let Some(target) = &settings.target {
                placement.knows(target)?;
                if settings.provider.is_some() {
                    return Err("it has a `provider` and a `target`; keep one".to_owned());
                }
            }
            settings.need.check()
        };
        // A name is one computer only at one provider.
        let names_none = |settings: &Table| {
            if settings.contains_key("private") {
                return Err(
                    "`private` names computers of one provider, so it belongs into \
                            `providers.NAME`"
                        .to_owned(),
                );
            }
            Ok(())
        };
        check(&general)?;
        names_none(&general)?;
        for (name, settings) in &providers {
            if settings.contains_key("target") {
                return Err(format!("the provider {name}: it cannot have a `target`"));
            }
            check(settings).map_err(|error| format!("the provider {name}: {error}"))?;
        }
        for (name, profile) in &profiles {
            check(&profile.settings)
                .and_then(|()| names_none(&profile.settings))
                .map_err(|error| format!("the profile {name}: {error}"))?;
        }
        Ok(Self {
            general,
            providers,
            profiles,
            usual_profile,
            layers,
            store,
            placement,
        })
    }

    /// The names of the kinds of machines, and whether it is the usual one.
    #[cfg(feature = "tui")]
    pub fn profiles(&self) -> impl Iterator<Item = (&str, bool)> {
        let usual = self.usual_profile.as_deref();
        (self.profiles.keys()).map(move |name| (&**name, usual == Some(name)))
    }

    /// The named profile, or the usual one.
    pub fn profile(&self, named: Option<&str>) -> Result<Option<String>, String> {
        let Some(name) = named.or(self.usual_profile.as_deref()) else {
            return Ok(None);
        };
        self.profiles
            .contains_key(name)
            .then(|| Some(name.to_owned()))
            .ok_or_else(|| format!("no machine profile is called {name}"))
    }

    /// The layers a profile's machines have.
    pub fn profile_layers(&self, profile: Option<&str>) -> Vec<String> {
        profile
            .and_then(|name| self.profiles.get(name))
            .map_or_default(|profile| profile.layers.clone())
    }

    /// The target and the provider that are configured, of which there is one at most. A profile
    /// comes before the project, and that before the general settings.
    pub fn usual_place(
        &self,
        profile: Option<&str>,
        repository: Option<&str>,
    ) -> (Option<String>, Option<String>) {
        let of = |settings: &Table| {
            let [provider, target] = PLACES.map(|name| {
                let value = settings.get(name).and_then(Value::as_str);
                value.map(str::to_owned)
            });
            (target.is_some() || provider.is_some()).then_some((target, provider))
        };
        let profile = profile.and_then(|name| self.profiles.get(name));
        let project = repository.and_then(|name| self.placement.projects.get(name));
        profile
            .and_then(|profile| of(&profile.settings))
            .or_else(|| Some((Some(project?.target.clone()?), None)))
            .or_else(|| of(&self.general))
            .unwrap_or_default()
    }

    /// The providers that such a place can lead to, or none when nothing is configured.
    pub fn providers_of<'s>(
        &'s self,
        (target, provider): &'s (Option<String>, Option<String>),
    ) -> BTreeSet<&'s str> {
        let targets = target
            .iter()
            .flat_map(|name| self.placement.targets_of(name));
        let targets = targets.map(|(_, target)| &*target.provider);
        targets.chain(provider.as_deref()).collect()
    }

    /// What a profile's work needs, and what all work needs.
    pub fn needs(&self, profile: Option<&str>) -> [NeedConfig; 2] {
        let of = |settings: &Table| typed(settings).map_or_default(|settings| settings.need);
        let profile = profile.and_then(|name| self.profiles.get(name));
        [
            profile.map_or_default(|profile| of(&profile.settings)),
            of(&self.general),
        ]
    }

    /// The settings before the provider is known, which may choose it.
    pub fn unplaced(&self, profile: Option<&str>) -> Result<MachinesConfig, String> {
        self.merged(profile, None, Begins::WithAll, false)
    }

    /// The settings of a machine of this provider. `existing` tells that its machines are computers
    /// the user already had, which only get what is set for the provider or the profile.
    ///
    /// `chosen` tells that the provider was named for this machine alone.
    pub fn placed(
        &self,
        profile: Option<&str>,
        provider: &str,
        existing: bool,
        chosen: bool,
    ) -> Result<MachinesConfig, String> {
        let begins = if existing {
            Begins::Empty
        } else {
            Begins::WithAll
        };
        self.merged(profile, Some(provider), begins, chosen)
    }

    /// The same of a computer that the user already had and calls private: it gets the usual sign-ins
    /// too, as the general settings say, unless a later level inherits nothing.
    pub fn placed_private(
        &self,
        profile: Option<&str>,
        provider: &str,
        chosen: bool,
    ) -> Result<MachinesConfig, String> {
        self.merged(profile, Some(provider), Begins::WithSignIns, chosen)
    }

    /// What the settings of this provider name by themselves.
    pub fn of_provider(&self, provider: &str) -> Result<MachinesConfig, String> {
        let own = self.providers.get(provider);
        own.map_or_else(
            || Ok(MachinesConfig::default()),
            |own| {
                let mut own = own.clone();
                keep_none(&mut own);
                typed(&own)
            },
        )
    }

    fn merged(
        &self,
        profile: Option<&str>,
        provider: Option<&str>,
        begins: Begins,
        named: bool,
    ) -> Result<MachinesConfig, String> {
        let mut settings = self.general.clone();
        let mut agent_is_meant = begins == Begins::WithAll;
        let mut signs_in = begins == Begins::WithSignIns;
        keep_none(&mut settings);
        if begins != Begins::WithAll {
            // Whoever shares nothing with any machine means these too.
            signs_in &= settings.get("inherit").and_then(Value::as_bool) != Some(false);
            let kept = SIGN_INS.map(|name| (name, settings.get(name).cloned()));
            clear(&mut settings);
            let kept = kept.into_iter().filter(|_| signs_in);
            settings.extend(kept.filter_map(|(name, value)| Some((name.to_owned(), value?))));
        }
        let profile = profile.and_then(|name| self.profiles.get(name));
        let chosen = profile.and_then(|profile| profile.settings.get("provider"));
        let general = settings.get("provider").cloned();
        // These are named by their provider, so the general ones are not for another.
        let elsewhere = chosen.is_some_and(|chosen| Some(chosen) != general.as_ref())
            || provider.is_some_and(|provider| {
                general
                    .as_ref()
                    .and_then(Value::as_str)
                    .map_or(named, |general| provider != general)
            });
        if elsewhere {
            settings.remove("size");
            settings.remove("project");
        }
        let mut own = profile.map(|profile| profile.settings.clone());
        // Those of a profile are for its provider in the same way.
        let meant = chosen.or(general.as_ref()).and_then(Value::as_str);
        if let (Some(own), Some(meant), Some(provider)) = (&mut own, meant, provider)
            && meant != provider
        {
            own.remove("size");
            own.remove("project");
        }
        let levels = [
            provider.and_then(|name| self.providers.get(name)),
            own.as_ref(),
        ];
        for level in levels.into_iter().flatten() {
            if level.get("inherit").and_then(Value::as_bool) == Some(false) {
                clear(&mut settings);
                signs_in = false;
            }
            let mut level = level.clone();
            let agent = level.get("agent").and_then(|agent| agent.get("harness"));
            let inherits = level.get("inherit").and_then(Value::as_bool) == Some(true);
            agent_is_meant |= agent.is_some() || inherits;
            keep_none(&mut level);
            give_way(&mut settings, &level);
            if PLACES.iter().any(|name| level.contains_key(*name)) {
                for name in PLACES {
                    settings.remove(name);
                }
            }
            for name in ADDED {
                if let (Some(Value::Array(before)), Some(Value::Array(after))) =
                    (settings.get(name), level.get_mut(name))
                {
                    after.splice(0..0, before.iter().cloned());
                }
            }
            // As `AgentConfig::with` does.
            if let (Some(Value::Table(before)), Some(Value::Table(after))) =
                (settings.get_mut("agent"), level.get("agent"))
                && after.contains_key("harness")
                && harness_of(after) != harness_of(before)
            {
                before.remove("model");
                before.remove("provider");
            }
            // A source or target takes the place of the earlier one, instead of joining it.
            if let (Some(Value::Table(before)), Some(Value::Table(after))) =
                (settings.get_mut("credentials"), level.get("credentials"))
            {
                for (name, after) in after {
                    if let Some(Value::Table(before)) = before.get_mut(name) {
                        before.retain(|part, _| after.get(part).is_none());
                    }
                }
            }
            let mut merged = Value::Table(settings);
            bcode_config::merge_config_values(&mut merged, Value::Table(level));
            let Value::Table(merged) = merged else {
                return Err("the machine settings are not a table".to_owned());
            };
            settings = merged;
        }
        Ok(MachinesConfig {
            agent_is_meant,
            signs_in,
            ..typed(&settings)?
        })
    }
}

/// What a machine gets before the settings of its provider and its profile say more.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Begins {
    /// What this computer has, and the general settings.
    WithAll,
    /// Of what is shared, only the usual sign-ins.
    WithSignIns,
    /// Nothing that is shared.
    Empty,
}

/// The harness that a settings table names, where `none` is Bcode's own agent.
fn harness_of(table: &Table) -> Option<&str> {
    table
        .get("harness")
        .and_then(Value::as_str)
        .filter(|harness| *harness != "none")
}

/// Forget what a machine would get from this computer.
fn clear(settings: &mut Table) {
    for name in SHARED {
        settings.remove(name);
    }
    settings.insert("inherit".to_owned(), Value::Boolean(false));
}

/// The sign-ins that have a setting from before there were rules.
const OLDER: [&str; 2] = ["claude", "github"];

/// The ways that the rules of one level allow for this name.
fn ways_of<'a>(level: &'a Table, name: &str) -> Option<&'a Value> {
    level.get("sign_ins")?.get(name)?.get("ways")
}

/// `none` holds, also over a rule beside it.
fn keep_none(level: &mut Table) {
    for name in OLDER {
        if level.get(name).and_then(Value::as_str) == Some("none")
            && let Some(Value::Table(rules)) = level.get_mut("sign_ins")
            && let Some(Value::Table(rule)) = rules.get_mut(name)
            && rule.contains_key("ways")
        {
            rule.insert("ways".to_owned(), Value::Array(Vec::new()));
        }
    }
}

/// Take out of the earlier `settings` the choices of ways that this later `level` replaces in other
/// words: by the older setting of a sign-in, or by allowing nothing at all.
fn give_way(settings: &mut Table, level: &Table) {
    let gives_nothing = ways_of(level, ALL)
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    if gives_nothing {
        for name in OLDER {
            settings.remove(name);
        }
    }
    let Some(Value::Table(rules)) = settings.get_mut("sign_ins") else {
        return;
    };
    for (name, rule) in rules.iter_mut() {
        let is_replaced = OLDER.contains(&name.as_str()) && level.contains_key(name);
        if (gives_nothing || is_replaced)
            && let Value::Table(rule) = rule
        {
            rule.remove("ways");
        }
    }
}

/// Why the settings are not used, with what helps. A setting that is unknown here may be a mistake or
/// one of a newer Bcode, which nobody can tell apart here.
fn refused(error: &str) -> String {
    let told = format!("invalid [plugins.config.\"{PLUGIN_ID}\"]: {error}");
    if !error.contains("unknown field") {
        return told;
    }
    format!(
        "{told}\nThis Bcode, {}, does not have that setting. If a newer one does, update this one. \
         Otherwise correct it in your settings or remove it",
        env!("CARGO_PKG_VERSION")
    )
}

fn typed(settings: &Table) -> Result<MachinesConfig, String> {
    Value::Table(settings.clone())
        .try_into()
        .map_err(|error| message(&error))
}

fn take<T: Default + serde::de::DeserializeOwned>(
    settings: &mut Table,
    name: &str,
) -> Result<T, String> {
    settings.remove(name).map_or_else(
        || Ok(T::default()),
        |value| {
            value
                .try_into()
                .map_err(|error| format!("{name}: {}", message(&error)))
        },
    )
}

fn message(error: &toml::de::Error) -> String {
    error.message().to_owned()
}

/// The configuration that only the user can change, and no repository.
///
/// # Errors
/// It cannot be read.
pub fn user_config() -> Result<BcodeConfig, String> {
    bcode_config::load_config_from_paths_with_overrides(
        &bcode_config::user_config_paths(),
        &overrides(),
    )
    .map_err(|error| error.to_string())
}

/// What the user put over those files for this invocation.
pub fn overrides() -> ConfigLoadOverrides {
    let mut overrides = ConfigLoadOverrides::from_environment();
    overrides.exclusive_config_path = bcode_config::process_exclusive_config_path();
    overrides
}

/// A path in the settings, where `~` is the home directory.
///
/// # Errors
/// The home directory is unknown.
pub fn local_path(path: &std::path::Path) -> Result<PathBuf, String> {
    path.strip_prefix("~").map_or_else(
        |_| Ok(path.to_owned()),
        |rest| {
            std::env::home_dir()
                .map(|home| home.join(rest))
                .ok_or_else(|| "the home directory is unknown".to_owned())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(text: &str) -> Settings {
        Settings::parse(text.parse::<Table>().expect("toml").into()).expect("settings")
    }

    #[test]
    fn a_path_may_begin_at_the_home_directory() {
        let home = std::env::home_dir().expect("home");
        let path = |path: &str| local_path(std::path::Path::new(path));
        assert_eq!(path("~/bcode-linux"), Ok(home.join("bcode-linux")));
        assert_eq!(path("/opt/bcode"), Ok("/opt/bcode".into()));
        assert_eq!(path("~other/x"), Ok("~other/x".into()));
    }

    #[test]
    fn a_later_level_says_the_ways_in_either_words_and_none_holds() {
        use crate::sign_ins::rules::Way;
        let general = "github = \"host\"\n[sign_ins.claude]\nways = [\"token\"]\n\
                       [sign_ins.codex]\nways = [\"copy\"]\ncopy_to = [\"kept\"]\n";
        let placed = |own: &str| {
            let settings = settings(&format!("{general}[providers.one]\n{own}"));
            settings.placed(None, "one", false, false).expect("placed")
        };
        let ways = |config: &MachinesConfig, name: &str| {
            let rule = config.sign_ins.get(name);
            rule.and_then(|rule| rule.ways.clone())
        };
        let config = placed("claude = \"none\"");
        assert_eq!(config.claude, Some(ClaudeSignIn::None));
        assert_eq!(ways(&config, "claude"), None);
        assert_eq!(ways(&config, "codex"), Some(vec![Way::Copy]));
        // Beside a rule of the same level, too.
        let config = placed("claude = \"none\"\nsign_ins.claude.ways = [\"token\"]");
        assert_eq!(ways(&config, "claude"), Some(Vec::new()));
        // Nothing at all is over everything before it, and where copies may go stays.
        let config = placed("sign_ins.\"*\".ways = []");
        assert_eq!((config.github, ways(&config, "claude")), (None, None));
        assert_eq!(ways(&config, "codex"), None);
        assert!(config.sign_ins["codex"].copy_to.is_some());
        assert_eq!(ways(&config, ALL), Some(Vec::new()));
        // Another rule for all leaves alone what was named.
        let config = placed("sign_ins.\"*\".ways = [\"relay\"]");
        assert_eq!(ways(&config, "claude"), Some(vec![Way::Token]));
    }

    fn levels() -> Settings {
        settings(
            r#"
            provider = "one"
            size = "big"
            project = "me/work"
            copy_of = "base"
            hours = 2.0
            profile = "web"
            config = ["all.toml"]
            instructions = ["all.md"]
            claude = "subscription"
            agent = { harness = "tool", model = "large", directory = "work" }
            [git]
            email = "all@example.com"
            [credentials.npm]
            from = { env = "A" }
            to = { env = "A" }
            [providers.one]
            config = ["one.toml"]
            git = { name = "One" }
            credentials.npm.from = { command = "print it" }
            [providers.ssh]
            git = { name = "Mine" }
            [profiles.web]
            layers = ["web"]
            hours = 5.0
            config = ["web.toml"]
            instructions = ["web.md", "more.md"]
            agent = { model = "small" }
            [profiles.other]
            provider = "two"
            agent = { harness = "none" }
            [profiles.untrusted]
            inherit = false
            git = { name = "Nobody" }
            [profiles.bare]
            "#,
        )
    }

    #[test]
    fn each_level_changes_only_what_it_names() {
        let levels = levels();
        let usual = levels.profile(None).expect("usual");
        assert_eq!(usual.as_deref(), Some("web"));
        assert_eq!(levels.profile_layers(usual.as_deref()), ["web"]);
        let web = levels
            .placed(Some("web"), "one", false, false)
            .expect("web");
        assert_eq!(web.hours, Some(5.0));
        assert_eq!(web.size.as_deref(), Some("big"));
        assert_eq!(web.copy_of.as_deref(), Some("base"));
        assert_eq!(web.git.name.as_deref(), Some("One"));
        assert_eq!(web.git.email.as_deref(), Some("all@example.com"));
        let files: Vec<_> = web.config.iter().filter_map(|file| file.to_str()).collect();
        assert_eq!(files, ["all.toml", "one.toml", "web.toml"]);
        let files: Vec<_> = web
            .instructions
            .iter()
            .filter_map(|file| file.to_str())
            .collect();
        assert_eq!(files, ["all.md", "web.md", "more.md"]);
        assert!(web.inherits());
        let npm = &web.credentials["npm"];
        assert_eq!(npm.from.command.as_deref(), Some("print it"));
        assert_eq!(
            (npm.from.env.as_deref(), npm.to.env.as_deref()),
            (None, Some("A"))
        );
        let bare = levels
            .placed(Some("bare"), "one", false, false)
            .expect("bare");
        assert_eq!(bare.hours, Some(2.0));
        assert!(levels.profile(Some("missing")).is_err());
    }

    #[test]
    fn a_model_stays_with_its_agent() {
        let levels = levels();
        let agent = |profile| levels.unplaced(Some(profile)).expect("settings").agent;
        let web = agent("web");
        assert_eq!(web.harness(), Some("tool"));
        assert_eq!(web.model.as_deref(), Some("small"));
        assert_eq!(web.directory.as_deref(), Some("work"));
        let own = agent("other");
        assert_eq!((own.harness(), own.model.as_deref()), (None, None));
        assert_eq!(own.directory.as_deref(), Some("work"));
        // What is chosen for one machine or task goes over the settings in the same way.
        let model = AgentConfig {
            model: Some("medium".to_owned()),
            ..AgentConfig::default()
        };
        let chosen = web.clone().with(model);
        assert_eq!(chosen.harness(), Some("tool"));
        assert_eq!(chosen.model.as_deref(), Some("medium"));
        assert_eq!(web.clone().with(own).model, None);
        assert_eq!(web.clone().with(AgentConfig::default()), web);
        // The same harness keeps the model, also when named again.
        let same = AgentConfig {
            harness: Some("tool".to_owned()),
            ..AgentConfig::default()
        };
        let chosen = web.with(same);
        assert_eq!(
            (chosen.harness(), chosen.model.as_deref()),
            (Some("tool"), Some("small"))
        );
        // Naming Bcode's own agent explicitly is the same as leaving it unnamed.
        let own_agent = AgentConfig {
            model: Some("medium".to_owned()),
            ..AgentConfig::default()
        };
        let explicit = AgentConfig {
            harness: Some("none".to_owned()),
            ..AgentConfig::default()
        };
        assert_eq!(own_agent.with(explicit).model.as_deref(), Some("medium"));
    }

    #[test]
    fn a_level_with_the_same_harness_keeps_the_model() {
        let same = settings(
            r#"
            agent = { harness = "tool", model = "large" }
            [profiles.same]
            agent = { harness = "tool" }
            [profiles.other]
            agent = { harness = "other" }
            "#,
        );
        let agent = |profile| same.unplaced(Some(profile)).expect("settings").agent;
        assert_eq!(agent("same").model.as_deref(), Some("large"));
        assert_eq!(agent("other").model, None);
        let own = settings(
            r#"
            agent = { model = "large" }
            [profiles.none]
            agent = { harness = "none" }
            "#,
        );
        let own = own.unplaced(Some("none")).expect("settings").agent;
        assert_eq!((own.harness(), own.model.as_deref()), (None, Some("large")));
    }

    #[test]
    fn commands_with_a_folder_wait_and_ask_unless_told_otherwise() {
        let run = |text| Settings::of(text).unplaced(None).expect("settings").run;
        let usual = run("");
        assert_eq!(
            (usual.unreachable, usual.wait_minutes),
            (Unreachable::Wait, 0)
        );
        assert_eq!(usual.changed, Changes::Ask);
        let other = run("run = { unreachable = \"here\", changed = \"always\", also = [\"a\"] }");
        assert_eq!(
            (other.unreachable, other.changed),
            (Unreachable::Here, Changes::Always)
        );
        assert_eq!(other.also, ["a"]);
    }

    #[test]
    fn sizes_stay_with_their_provider() {
        let levels = levels();
        let other = levels.unplaced(Some("other")).expect("other");
        assert_eq!(other.provider.as_deref(), Some("two"));
        assert_eq!(other.size, None);
        assert_eq!(
            levels.placed(None, "two", false, false).expect("two").size,
            None
        );
        assert_eq!(other.project, None);
        let general = levels.unplaced(None).expect("general");
        assert!(general.size.is_some() && general.project.is_some());
    }

    #[test]
    fn the_size_of_a_profile_is_for_its_provider() {
        let levels = settings(
            r#"
            [profiles.heavy]
            provider = "one"
            size = "large"
            project = "me/work"
            hours = 8.0
            [profiles.any]
            size = "large"
            [providers.two]
            size = "arm"
            "#,
        );
        let placed = |profile, provider| {
            let named = levels.placed(Some(profile), provider, false, true);
            let named = named.expect("settings");
            (named.size, named.project, named.hours)
        };
        let large = Some("large".to_owned());
        let work = Some("me/work".to_owned());
        assert_eq!(placed("heavy", "one"), (large.clone(), work, Some(8.0)));
        let arm = Some("arm".to_owned());
        assert_eq!(placed("heavy", "two"), (arm, None, Some(8.0)));
        // Nobody said whose it is.
        assert_eq!(placed("any", "one").0, large);
    }

    #[test]
    fn a_machine_can_get_only_what_is_named_for_it() {
        let levels = levels();
        let untrusted = levels
            .placed(Some("untrusted"), "one", false, false)
            .expect("untrusted");
        // A computer the user already had is like that without being told.
        let mine = levels.placed(None, "ssh", true, false).expect("mine");
        for (machine, name) in [(untrusted, "Nobody"), (mine, "Mine")] {
            assert!(!machine.inherits());
            assert!(machine.config.is_empty() && machine.credentials.is_empty());
            assert_eq!(machine.claude, None);
            assert_eq!(machine.git.name.as_deref(), Some(name));
            assert_eq!(machine.git.email, None);
            assert_eq!(machine.hours, Some(2.0));
        }
    }

    #[test]
    fn mistakes_show_at_every_level() {
        for text in [
            "szie = 1",
            "[providers.one]\nszie = 1",
            "[profiles.web]\nszie = 1",
            "[profiles.web]\nlayers = 1",
            "[layers.web]\nruns = \"x\"",
            "[credentials.npm]\nform = { env = \"A\" }",
        ] {
            let parsed = Settings::parse(text.parse::<Table>().expect("toml").into());
            assert!(parsed.is_err(), "{text}");
        }
    }

    #[test]
    fn an_unknown_setting_is_refused_with_what_helps() {
        let read = |text: &str| {
            let settings = toml::from_str::<Table>(text).expect("toml");
            let mut config = BcodeConfig::default();
            (config.plugins.config).insert(PLUGIN_ID.to_owned(), Value::Table(settings));
            Settings::read(&config).expect_err("a mistake")
        };
        let unknown = read("[profiles.web]\nnot_yet = 1");
        for part in [
            "the profile web",
            "`not_yet`",
            env!("CARGO_PKG_VERSION"),
            "newer",
        ] {
            assert!(unknown.contains(part), "{unknown}");
        }
        assert!(!read("hours = \"two\"").contains("newer"));
    }
}
