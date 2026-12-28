//! Credentials that stay on this computer, because of what speaks against them where a machine is.
//!
//! Only the settings of that provider can send one there all the same. Its own access to the user's
//! broker is none of them.
use crate::{
    claude::{ClaudeSignIn, SignIn},
    cli::{claude_sign_in, printable},
    config::{self, CredentialConfig, GithubSignIn, MachinesConfig, Settings},
    credentials::Slot,
    github,
    providers::Provider,
};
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
struct Held {
    called: String,
    /// The line in the settings of the provider that sends it.
    setting: String,
}

const fn brings_github(choice: Option<GithubSignIn>) -> bool {
    matches!(choice, Some(GithubSignIn::Machine | GithubSignIn::Host))
}

const fn brings_claude(choice: Option<ClaudeSignIn>) -> bool {
    matches!(choice, Some(ClaudeSignIn::Subscription))
}

/// Settle what Claude Code signs in with, by the choice for this machine or the settings, and leave
/// in the settings only the credentials that may go there. Returns what to say when any stays here.
pub async fn settle(
    settings: &Settings,
    provider: &Provider<'_>,
    config: &mut MachinesConfig,
    claude: Option<ClaudeSignIn>,
) -> Result<(Option<SignIn>, Option<String>), String> {
    let Some(concern) = &provider.concern else {
        return Ok((claude_sign_in(claude, config)?, None));
    };
    let named = settings.of_provider(&provider.info.provider_id)?;
    let mut held = Vec::new();
    let sign_in = settle_claude(&named, config, claude, &mut held)?;
    // One that came with the disk or was sent earlier goes away, but not from the user's own computer,
    // or while nobody can say whether it has to.
    let clears = !concern.is_unsure && !provider.info.existing;
    let sign_in = sign_in.or_else(|| clears.then_some(SignIn::None));
    settle_github(&named, config, &mut held).await;
    let info = &provider.info;
    let of_place = settings.placed(None, &info.provider_id, info.existing, false)?;
    config.credentials.retain(|name, credential| {
        let is_named = (named.credentials.get(name)).is_some_and(|named| named.enabled);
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
    let note = (!held.is_empty()).then(|| told(provider, concern, &held));
    Ok((sign_in, note))
}

fn settle_claude(
    named: &MachinesConfig,
    config: &MachinesConfig,
    choice: Option<ClaudeSignIn>,
    held: &mut Vec<Held>,
) -> Result<Option<SignIn>, String> {
    let choice = choice.or(config.claude);
    let stays = match choice {
        None => true,
        Some(ClaudeSignIn::Subscription) => !brings_claude(named.claude),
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
        Some(SignIn::None)
    } else if !is_held {
        usual?
    } else if has_broker {
        // Nobody chose anything, so the next way counts.
        Some(SignIn::Broker)
    } else {
        Some(SignIn::None)
    })
}

async fn settle_github(named: &MachinesConfig, config: &mut MachinesConfig, held: &mut Vec<Held>) {
    if github::brokered(config)
        || matches!(
            config.github,
            Some(GithubSignIn::None | GithubSignIn::Broker)
        )
    {
        return;
    }
    if brings_github(config.github) && brings_github(named.github) {
        // Another level must not send more than was named for this place.
        if config.github != named.github {
            config.github = Some(GithubSignIn::Machine);
        }
        return;
    }
    // Whatever keeps it from being read, there is nothing to hold back then.
    if let Ok(github::Chosen {
        github: Some(_), ..
    }) = github::choose(config).await
    {
        let is_saved = config.github != Some(GithubSignIn::Host)
            && github::saved().is_ok_and(|saved| saved.is_some());
        let which = if is_saved { "machine" } else { "host" };
        held.push(Held {
            called: "your GitHub sign-in".to_owned(),
            setting: format!("github = \"{which}\""),
        });
    }
    config.github = Some(GithubSignIn::None);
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

fn told(provider: &Provider<'_>, concern: &Concern, held: &[Held]) -> String {
    let called: Vec<_> = held.iter().map(|one| &*one.called).collect();
    let mut text = format!(
        "{} does not get {}. {}\nTo send this all the same, add to your settings:\n  \
         [plugins.config.\"bcode.machines\".providers.{}]",
        provider.info.display_name,
        called.join(", "),
        concern.why,
        key(&provider.info.provider_id)
    );
    for one in held {
        let _ = write!(text, "\n  {}", one.setting);
    }
    text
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

/// Whether a renewed credential stays here too, although the machine has an older one.
///
/// # Errors
/// The settings cannot be read, or the provider could not say what speaks against it. The machine
/// is better left as it is then.
pub fn stays(provider: &Provider<'_>, slot: Slot) -> Result<bool, String> {
    let Some(concern) = &provider.concern else {
        return Ok(false);
    };
    let named = Settings::load()?.of_provider(&provider.info.provider_id)?;
    let is_named = match slot {
        Slot::Claude => brings_claude(named.claude),
        Slot::Github => brings_github(named.github),
    };
    if !is_named && concern.is_unsure {
        return Err(concern.why.clone());
    }
    Ok(!is_named)
}

#[cfg(test)]
#[path = "held_tests.rs"]
mod tests;
