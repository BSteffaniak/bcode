//! The two sign-ins that machines had before there were rules, with settings of their own.
//!
//! Their credentials are kept, renewed and ended by [`crate::credentials`], in the files where earlier
//! versions of Bcode on this computer and on machines look for them. The rules hold for them too: this
//! says them in the words of those settings.
use super::{
    plan::rules_for,
    rules::{ALL, Settled, Way, settle},
};
use crate::{
    claude::ClaudeSignIn,
    config::{GithubSignIn, MachinesConfig},
    credentials::{Slot, has_ended},
    record::Record,
};
use bcode_machine_models::KindOfMachines;

/// How the sign-in of this computer may be used, where it would be copied.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Copies {
    /// Whether this kind of machine may get one.
    pub allowed: bool,
    /// Whether a rule chose it, which is no reason to stop when there is none.
    pub by_rule: bool,
}

/// The rule for one of the two, when the user has one that goes over the older setting.
fn ruled(
    config: &MachinesConfig,
    record: &Record,
    slot: Slot,
    has_setting: bool,
) -> Option<Settled> {
    let rules = rules_for(config, &record.ways);
    let has = |name: &str| rules.get(name).is_some_and(|rule| rule.ways.is_some());
    let holds = has(slot.kind()) || (!has_setting && has(ALL));
    holds.then(|| settle(&rules, slot.kind(), config.inherits()))
}

/// Whether one is saved here that did not end.
fn is_saved(slot: Slot) -> Result<bool, String> {
    let saved = slot.saved()?;
    saved.map_or(Ok(false), |secret| {
        has_ended(&secret.token).map(|ended| !ended)
    })
}

/// The first allowed way that is ready.
fn first(rule: &Settled, slot: Slot, relays: bool, copies: bool) -> Result<Option<Way>, String> {
    for way in rule.ways() {
        let is_ready = match way {
            Way::Relay => relays,
            Way::Token => is_saved(slot)?,
            Way::Copy => copies,
        };
        if is_ready {
            return Ok(Some(*way));
        }
    }
    Ok(None)
}

/// Put what the rules say into the older settings of one machine.
///
/// # Errors
/// When a saved credential, or which ones have ended, cannot be read.
pub fn apply(
    config: &mut MachinesConfig,
    record: &Record,
    kind: &KindOfMachines,
) -> Result<Copies, String> {
    let has = |name: &str| {
        let broker = config.broker.as_ref();
        broker.is_some_and(|broker| broker.credential(name).is_some())
    };
    // What was chosen for this machine alone, before there were rules, goes over its settings.
    let has_setting = config.claude.or(record.claude).is_some();
    if record.claude.is_none()
        && let Some(rule) = ruled(config, record, Slot::Claude, has_setting)
    {
        let way = first(&rule, Slot::Claude, has(Slot::Claude.kind()), false)?;
        config.claude = Some(match way {
            Some(Way::Relay) => ClaudeSignIn::Broker,
            Some(Way::Token) => ClaudeSignIn::Subscription,
            Some(Way::Copy) | None => ClaudeSignIn::None,
        });
    }
    let rules = rules_for(config, &record.ways);
    let mut copies = Copies {
        allowed: settle(&rules, Slot::Github.kind(), true).copies_to(kind),
        by_rule: false,
    };
    if let Some(rule) = ruled(config, record, Slot::Github, config.github.is_some()) {
        let way = first(
            &rule,
            Slot::Github,
            has(Slot::Github.kind()),
            copies.allowed,
        )?;
        config.github = Some(match way {
            Some(Way::Relay) => GithubSignIn::Broker,
            Some(Way::Token) => GithubSignIn::Machine,
            Some(Way::Copy) => GithubSignIn::Host,
            None => GithubSignIn::None,
        });
        copies.by_rule = true;
    }
    Ok(copies)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Settings, credentials::Secret};

    const PRIVATE: KindOfMachines = KindOfMachines {
        private: true,
        kept: true,
    };
    const RUNNER: KindOfMachines = KindOfMachines {
        private: false,
        kept: false,
    };

    fn settled(settings: &str, record: &Record, kind: &KindOfMachines) -> (MachinesConfig, Copies) {
        let mut config = Settings::of(settings).unplaced(None).expect("settings");
        let copies = apply(&mut config, record, kind).expect("applied");
        (config, copies)
    }

    #[test]
    fn older_settings_mean_what_they_did_and_rules_go_over_them() {
        let directory = tempfile::tempdir().expect("directory");
        crate::record::use_directory(directory.path().join("machines"));
        let none = Record::default();
        let (config, copies) = settled("", &none, &PRIVATE);
        assert_eq!((config.claude, config.github), (None, None));
        assert!(copies.allowed && !copies.by_rule);
        assert!(!settled("", &none, &RUNNER).1.allowed);
        // A rule for all sign-ins leaves alone what has a setting of its own.
        let all = "github = \"host\"\nclaude = \"none\"\n[sign_ins.\"*\"]\nways = []";
        let (config, _) = settled(all, &none, &PRIVATE);
        assert_eq!(config.github, Some(GithubSignIn::Host));
        // One that names it does not.
        let named = "github = \"host\"\n[sign_ins.github]\nways = []";
        let (config, _) = settled(named, &none, &PRIVATE);
        assert_eq!(config.github, Some(GithubSignIn::None));

        let ways = "[sign_ins.github]\nways = [\"token\", \"copy\"]\n[sign_ins.claude]\nways = [\"token\"]";
        let (config, copies) = settled(ways, &none, &PRIVATE);
        assert_eq!(config.github, Some(GithubSignIn::Host));
        assert_eq!(config.claude, Some(ClaudeSignIn::None));
        assert!(copies.by_rule);
        let (config, _) = settled(ways, &none, &RUNNER);
        assert_eq!(config.github, Some(GithubSignIn::None));
        let secret = Secret::new("gho_0123456789abcdefABCD");
        Slot::Github.save(&secret).expect("saved");
        let (config, _) = settled(ways, &none, &RUNNER);
        assert_eq!(config.github, Some(GithubSignIn::Machine));

        // What was chosen for one machine goes over all of it.
        let alone = Record {
            ways: [("github".to_owned(), Vec::new())].into(),
            ..Record::default()
        };
        let (config, _) = settled(ways, &alone, &PRIVATE);
        assert_eq!(config.github, Some(GithubSignIn::None));
    }
}
