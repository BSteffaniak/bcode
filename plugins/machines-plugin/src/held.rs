//! Credentials that stay on this computer, because of what speaks against them where a machine is.
//!
//! Only the settings of that provider can send one there all the same. Its own access to the user's
//! broker is none of them.
use crate::{
    claude::{ClaudeSignIn, SignIn},
    cli::{claude_sign_in, printable},
    config::{self, CredentialConfig, GithubSignIn, MachinesConfig, Settings},
    credentials::Slot,
    github, private,
    providers::{Provider, UNKNOWN_KIND},
    record,
    sign_ins::{
        older::{self, Copies, Next},
        rules::{self, Way},
    },
};
use bcode_machine_models::{KindOfMachines, Machine};
use std::fmt::Write as _;

/// What speaks against credentials on a provider's machines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Concern {
    /// One sentence for the user, and the page that says so.
    pub why: String,
    /// Whether its plugin could only not say whether anything does.
    pub is_unsure: bool,
}

/// One that would be on the machine otherwise.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Held {
    pub called: String,
    /// The line in the settings of the provider that sends it.
    pub setting: String,
}

/// The kind by which the rules are read while nobody can tell it. What they would send to the user's
/// own machines is held back then, and the user is told.
const SUPPOSED: KindOfMachines = KindOfMachines {
    private: true,
    kept: true,
    against_credentials: None,
};

/// What may go to the machines of one provider.
#[derive(Clone, Debug)]
pub struct Limits {
    concern: Option<Concern>,
    kind: KindOfMachines,
    /// What the settings of the provider name by themselves.
    named: Box<MachinesConfig>,
    provider_id: String,
    called: String,
    /// Whether what came with the disk or was sent earlier has to go as well.
    pub clears: bool,
}

impl Limits {
    pub fn of(settings: &Settings, provider: &Provider<'_>) -> Result<Self, String> {
        let info = &provider.info;
        let concern = provider.concern.clone();
        let is_unsure = concern.as_ref().is_some_and(|concern| concern.is_unsure);
        Ok(Self {
            kind: if is_unsure {
                SUPPOSED
            } else {
                provider.kind.clone()
            },
            named: Box::new(settings.of_provider(&info.provider_id)?),
            provider_id: info.provider_id.clone(),
            called: info.display_name.clone(),
            // Not from the user's own computer, or while nobody can say whether it has to.
            clears: concern.is_some() && !is_unsure && !info.existing,
            concern,
        })
    }

    /// Whether the settings of the provider say themselves what Claude Code signs in with there.
    pub fn names_claude(&self) -> bool {
        self.named.claude.is_some_and(|it| it != ClaudeSignIn::None)
    }

    /// Whether the settings of the provider call this name private, whatever has it.
    pub fn names_private(&self, name: &str) -> bool {
        self.named.private.contains(name)
    }

    /// The same for one of its machines, which its provider knows by `identity`. The user may have said that nobody else gets at it, or be
    /// asked with `ask` when it is another one than they said that of. Returns whether they said so,
    /// and what to tell them when they did of another.
    ///
    /// # Errors
    /// When that is not known.
    pub fn on(
        mut self,
        name: &str,
        identity: &str,
        ask: impl FnOnce(&str) -> private::Word,
    ) -> Result<(Self, bool, Option<String>), String> {
        let is = private::settle(
            &self.named.private,
            &self.provider_id,
            (name, identity),
            ask,
        )?;
        let is_named = is == private::Is::Private;
        self.kind.private |= is_named;
        let told = match is {
            private::Is::Another(told) if !self.kind.private => Some(told),
            _ => None,
        };
        Ok((self, is_named, told))
    }

    /// What one of these machines is known by, which matters only where its name is called private.
    pub async fn identity(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
    ) -> Result<String, String> {
        if self.names_private(&machine.name) {
            return provider.identity(machine).await;
        }
        Ok(machine.id.clone())
    }

    /// Those of machines of this kind, against which nothing speaks.
    pub fn open(kind: KindOfMachines) -> Self {
        Self {
            concern: None,
            kind,
            named: Box::default(),
            provider_id: String::new(),
            called: String::new(),
            clears: false,
        }
    }

    /// The kind by which the rules are read. What they choose has to be let through as well.
    pub const fn kind(&self) -> &KindOfMachines {
        &self.kind
    }

    /// Whether it is known that nobody but the user can get at them.
    pub fn is_private(&self) -> bool {
        self.kind.private && !self.is_unsure()
    }

    pub fn is_unsure(&self) -> bool {
        self.concern.as_ref().is_some_and(|it| it.is_unsure)
    }

    /// Whether a sign-in may go there in this way: when nothing speaks against it, or the settings of
    /// the provider name both. The broker gives a machine access of its own, and nothing of the user's.
    pub fn lets(&self, name: &str, way: Way) -> bool {
        if way == Way::Relay || self.concern.is_none() {
            return true;
        }
        let (claude, github) = (self.named.claude, self.named.github);
        // Whoever names this computer's own sign-in lets the narrower one go as well.
        let older = match (Slot::of(name), way) {
            (Some(Slot::Claude), Way::Token) => brings_claude(claude),
            (Some(Slot::Github), Way::Token) => brings_github(github),
            (Some(Slot::Github), Way::Copy) => github == Some(GithubSignIn::Host),
            _ => false,
        };
        let rule = rules::settle(&self.named.sign_ins, name, false);
        // A rule for all sign-ins leaves alone what has a setting of its own.
        let has_setting = match Slot::of(name) {
            Some(Slot::Claude) => claude.is_some(),
            Some(Slot::Github) => github.is_some(),
            _ => false,
        };
        if has_setting && !rule.is_named() {
            return older;
        }
        // Which kind a rule asks for cannot be seen now.
        let is_of_kind = way != Way::Copy || !self.is_unsure() || rule.copies_to(&UNKNOWN_KIND);
        older || (rule.ways().contains(&way) && is_of_kind)
    }

    /// A sign-in that stays here though the rules send it in this way.
    pub fn hold(&self, name: &str, title: &str, way: Way) -> Held {
        let (name, way_name) = (key(name), way.name());
        let setting = if way == Way::Copy && self.is_unsure() {
            format!(
                "sign_ins.{name} = {{ ways = [\"{way_name}\"], copy_to = [\"private\", \"shared\"] }}"
            )
        } else {
            format!("sign_ins.{name}.ways = [\"{way_name}\"]")
        };
        Held {
            called: title.to_owned(),
            setting,
        }
    }

    /// What to say of those that stay here, if any do.
    pub fn told(&self, held: &[Held]) -> Option<String> {
        let concern = self.concern.as_ref().filter(|_| !held.is_empty())?;
        let called: Vec<_> = held.iter().map(|one| &*one.called).collect();
        let later = if concern.is_unsure {
            " Try again later."
        } else {
            ""
        };
        let mut text = format!(
            "{} does not get {}. {}{later}\nTo send this all the same, add to your settings:\n  \
             [plugins.config.\"bcode.machines\".providers.{}]",
            self.called,
            called.join(", "),
            concern.why,
            key(&self.provider_id)
        );
        for one in held {
            let _ = write!(text, "\n  {}", one.setting);
        }
        Some(text)
    }
}

const fn brings_github(choice: Option<GithubSignIn>) -> bool {
    matches!(choice, Some(GithubSignIn::Machine | GithubSignIn::Host))
}

const fn brings_claude(choice: Option<ClaudeSignIn>) -> bool {
    matches!(choice, Some(ClaudeSignIn::Subscription))
}

/// Settle what Claude Code signs in with, by the choice for this machine or the settings, and leave
/// in the settings only the credentials that may go there. `next` is what the rules say of one that
/// stays here. Returns what to say when any does.
pub async fn settle(
    settings: &Settings,
    provider: &Provider<'_>,
    limits: &Limits,
    config: &mut MachinesConfig,
    claude: Option<ClaudeSignIn>,
    (copies, next): (Copies, Next),
) -> Result<(Option<SignIn>, Option<String>), String> {
    if limits.concern.is_none() {
        return Ok((claude_sign_in(claude, config)?, None));
    }
    let mut held = Vec::new();
    let sign_in = settle_claude(limits, config, claude, next.claude, &mut held)?;
    // One that came with the disk or was sent earlier goes away.
    let sign_in = sign_in.or_else(|| limits.clears.then_some(SignIn::None));
    settle_github(limits, config, (copies, next.github), &mut held).await;
    let info = &provider.info;
    let of_place = settings.placed(None, &info.provider_id, info.existing, false)?;
    config.credentials.retain(|name, credential| {
        let is_named = (limits.named.credentials.get(name)).is_some_and(|named| named.enabled);
        // As for GitHub, a profile must not send another one than was named for this place.
        if is_named
            && let Some(own) = of_place.credentials.get(name)
            && own.from.is_given()
        {
            credential.from.clone_from(&own.from);
        }
        if !is_named && credential.enabled && exists(credential) {
            held.push(Held {
                called: format!("the credential {name}"),
                setting: format!("credentials.{}.enabled = true", key(name)),
            });
        }
        is_named
    });
    Ok((sign_in, limits.told(&held)))
}

fn settle_claude(
    limits: &Limits,
    config: &MachinesConfig,
    choice: Option<ClaudeSignIn>,
    next: Option<ClaudeSignIn>,
    held: &mut Vec<Held>,
) -> Result<Option<SignIn>, String> {
    let choice = choice.or(config.claude);
    let stays = match choice {
        None => true,
        Some(ClaudeSignIn::Subscription) => !limits.lets(Slot::Claude.kind(), Way::Token),
        Some(ClaudeSignIn::Broker | ClaudeSignIn::None) => false,
    };
    let usual = claude_sign_in(choice, config);
    if !stays {
        return usual;
    }
    let is_held = matches!(usual, Ok(Some(SignIn::Subscription(_))));
    if is_held {
        held.push(Held {
            called: "your Claude token".to_owned(),
            setting: "claude = \"subscription\"".to_owned(),
        });
    }
    let broker = config.broker.as_ref();
    let has_broker = broker.is_some_and(|broker| broker.claude.is_some());
    Ok(if choice.is_some() {
        Some(match next {
            Some(ClaudeSignIn::Broker) if has_broker => SignIn::Broker,
            _ => SignIn::None,
        })
    } else if !is_held {
        usual?
    } else if has_broker {
        // Nobody chose anything, so the next way counts.
        Some(SignIn::Broker)
    } else {
        Some(SignIn::None)
    })
}

async fn settle_github(
    limits: &Limits,
    config: &mut MachinesConfig,
    (copies, next): (Copies, Option<GithubSignIn>),
    held: &mut Vec<Held>,
) {
    let name = Slot::Github.kind();
    if github::brokered(config) {
        return;
    }
    match config.github {
        Some(GithubSignIn::None | GithubSignIn::Broker) => return,
        Some(GithubSignIn::Machine) if limits.lets(name, Way::Token) => return,
        Some(GithubSignIn::Host) if limits.lets(name, Way::Copy) => return,
        // Another level must not send more than was named for this place.
        Some(GithubSignIn::Host) if next.is_none() && limits.lets(name, Way::Token) => {
            config.github = Some(GithubSignIn::Machine);
            return;
        }
        _ => {}
    }
    // Whatever keeps it from being read, there is nothing to hold back then.
    if let Ok(github::Chosen {
        github: Some(_), ..
    }) = github::choose(config, copies).await
    {
        let is_saved = config.github != Some(GithubSignIn::Host)
            && github::saved().is_ok_and(|saved| saved.is_some());
        let which = if is_saved { "machine" } else { "host" };
        held.push(Held {
            called: "your GitHub sign-in".to_owned(),
            setting: format!("github = \"{which}\""),
        });
    }
    config.github = next.or(Some(GithubSignIn::None));
}

/// Whether there is such a credential here, as far as that shows without a command.
fn exists(credential: &CredentialConfig) -> bool {
    let from = &credential.from;
    from.command.is_some()
        || (from.env.as_ref())
            .and_then(std::env::var_os)
            .is_some_and(|value| !value.is_empty())
        || (from.file.as_ref())
            .is_some_and(|path| config::local_path(path).is_ok_and(|path| path.exists()))
}

/// A name as a key of TOML.
fn key(name: &str) -> String {
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
    if !name.is_empty() && name.bytes().all(is_plain) {
        name.to_owned()
    } else {
        toml::Value::String(name.to_owned()).to_string()
    }
}

/// What to say when Bcode's settings go to a new machine there with these `keys` written in them.
pub fn told_of_keys(provider: &Provider<'_>, keys: &[String]) -> Option<String> {
    let concern = provider.concern.as_ref().filter(|_| !keys.is_empty())?;
    let keys: Vec<_> = keys.iter().map(|name| printable(name)).collect();
    Some(format!(
        "{} gets your Bcode settings as they are, and what looks like a key is written in them: {}. \
         {}\nTo keep it here, put it into an environment variable or a saved sign-in, or set \
         `inherit = false` for this provider.",
        provider.info.display_name,
        keys.join(", "),
        concern.why
    ))
}

/// Refuse a machine that starts with the disk of another one and is not set up: whatever credentials
/// came with it would stay there.
pub fn may_stay_as_copied(provider: &Provider<'_>) -> Result<(), String> {
    let Some(concern) = &provider.concern else {
        return Ok(());
    };
    Err(format!(
        "a copy keeps the credentials of the first machine until it is set up, so leave out \
         `--no-setup` at {}. {}",
        provider.info.display_name, concern.why
    ))
}

/// The limits of one machine as they are known, without a question to the user.
///
/// # Errors
/// When the settings cannot be used, or the machine cannot be told from another one of its name.
pub async fn limits_of(
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Limits, String> {
    let limits = Limits::of(settings, provider)?;
    let identity = limits.identity(provider, machine).await?;
    let nobody = |_: &str| private::Word::Nobody;
    let (limits, _, _) = limits.on(&machine.name, &identity, nobody)?;
    Ok(limits)
}

/// Whether a renewed credential stays here too, although the machine has an older one.
///
/// # Errors
/// The settings cannot be read, or nobody could say what speaks against it. The machine is better left
/// as it is then.
pub async fn stays(provider: &Provider<'_>, machine: &Machine, slot: Slot) -> Result<bool, String> {
    if provider.concern.is_none() && !provider.info.existing {
        return Ok(false);
    }
    stays_by(&Settings::load()?, provider, machine, slot).await
}

async fn stays_by(
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    slot: Slot,
) -> Result<bool, String> {
    let limits = Limits::of(settings, provider)?;
    if let Some(concern) = &provider.concern
        && !limits.lets(slot.kind(), Way::Token)
    {
        return if concern.is_unsure {
            Err(concern.why.clone())
        } else {
            Ok(true)
        };
    }
    if !provider.info.existing {
        return Ok(false);
    }
    // The settings may give a computer that the user already had none any more, as when they no
    // longer call it private.
    let id = &provider.info.provider_id;
    let record = record::load_or_new(id, machine);
    let profile = record.profile.as_deref();
    let identity = limits.identity(provider, machine).await?;
    let nobody = |_: &str| private::Word::Nobody;
    let (limits, is_private, _) = limits.on(&machine.name, &identity, nobody)?;
    let mut config = if is_private {
        settings.placed_private(profile, id, false)?
    } else {
        settings.placed(profile, id, true, false)?
    };
    older::apply(&mut config, &record, &limits)?;
    let gets = match slot {
        Slot::Claude => (record.claude.or(config.claude))
            .map_or_else(|| config.signs_in(), |it| it == ClaudeSignIn::Subscription),
        Slot::Github => (config.github).map_or_else(
            || config.signs_in() && !github::brokered(&config),
            |it| brings_github(Some(it)),
        ),
    };
    Ok(!gets)
}

#[cfg(test)]
#[path = "held_tests.rs"]
mod tests;
