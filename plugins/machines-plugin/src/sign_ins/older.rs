//! The two sign-ins that machines had before there were rules, with settings of their own.
//!
//! Their credentials are kept, renewed and ended by [`crate::credentials`], in the files where earlier
//! versions of Bcode on this computer and on machines look for them. The rules hold for them too: this
//! says them in the words of those settings.
use super::{
    plan::rules_for,
    rules::{ALL, Settled, Way, gives_nothing, settle},
};
use crate::{
    claude::ClaudeSignIn,
    config::{GithubSignIn, MachinesConfig},
    credentials::{Slot, has_ended},
    held::Limits,
    record::Record,
};

/// How the sign-in of this computer may be used, where it would be copied.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Copies {
    /// Whether this kind of machine may get one.
    pub allowed: bool,
    /// Whether a rule chose it, which is no reason to stop when there is none.
    pub by_rule: bool,
}

/// What the rules say when the first choice has to stay on this computer. Nothing when no rule chose it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Next {
    pub claude: Option<ClaudeSignIn>,
    pub github: Option<GithubSignIn>,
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
    holds.then(|| settle(&rules, slot.kind(), config.signs_in()))
}

/// Whether one is saved here that did not end.
fn is_saved(slot: Slot) -> Result<bool, String> {
    let saved = slot.saved()?;
    saved.map_or(Ok(false), |secret| {
        has_ended(&secret.token).map(|ended| !ended)
    })
}

/// The first allowed way that is ready, of all or of those that the limits let through.
fn first(
    rule: &Settled,
    slot: Slot,
    (relays, copies): (bool, bool),
    limits: Option<&Limits>,
) -> Result<Option<Way>, String> {
    let lets = |way: &&Way| limits.is_none_or(|limits| limits.lets(slot.kind(), **way));
    for way in rule.ways().iter().filter(lets) {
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

const fn for_claude(way: Option<Way>) -> ClaudeSignIn {
    match way {
        Some(Way::Relay) => ClaudeSignIn::Broker,
        Some(Way::Token) => ClaudeSignIn::Subscription,
        Some(Way::Copy) | None => ClaudeSignIn::None,
    }
}

const fn for_github(way: Option<Way>) -> GithubSignIn {
    match way {
        Some(Way::Relay) => GithubSignIn::Broker,
        Some(Way::Token) => GithubSignIn::Machine,
        Some(Way::Copy) => GithubSignIn::Host,
        None => GithubSignIn::None,
    }
}

/// Put what the rules say into the older settings of one machine, whether or not it may go there.
///
/// # Errors
/// When a saved credential, or which ones have ended, cannot be read.
pub fn apply(
    config: &mut MachinesConfig,
    record: &Record,
    limits: &Limits,
) -> Result<(Copies, Next), String> {
    let mut next = Next::default();
    let has = |name: &str| {
        let broker = config.broker.as_ref();
        broker.is_some_and(|broker| broker.credential(name).is_some())
    };
    // Whoever wants this machine to have nothing means these too, whatever the settings say.
    let is_set = !gives_nothing(&record.ways);
    // What was chosen for this machine alone, before there were rules, goes over its settings.
    let has_setting = record.claude.is_some() || (is_set && config.claude.is_some());
    if record.claude.is_none()
        && let Some(rule) = ruled(config, record, Slot::Claude, has_setting)
    {
        let ready = (has(Slot::Claude.kind()), false);
        next.claude = Some(for_claude(first(&rule, Slot::Claude, ready, Some(limits))?));
        config.claude = Some(for_claude(first(&rule, Slot::Claude, ready, None)?));
    }
    let rules = rules_for(config, &record.ways);
    let mut copies = Copies {
        allowed: settle(&rules, Slot::Github.kind(), true).copies_to(limits.kind()),
        by_rule: false,
    };
    if let Some(rule) = ruled(
        config,
        record,
        Slot::Github,
        is_set && config.github.is_some(),
    ) {
        let ready = (has(Slot::Github.kind()), copies.allowed);
        next.github = Some(for_github(first(&rule, Slot::Github, ready, Some(limits))?));
        config.github = Some(for_github(first(&rule, Slot::Github, ready, None)?));
        copies.by_rule = true;
    }
    Ok((copies, next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Settings, credentials::Secret};
    use bcode_machine_models::KindOfMachines;

    const PRIVATE: KindOfMachines = KindOfMachines {
        private: true,
        kept: true,
        against_credentials: None,
    };
    const RUNNER: KindOfMachines = KindOfMachines {
        private: false,
        kept: false,
        against_credentials: None,
    };

    fn settled(settings: &str, record: &Record, kind: &KindOfMachines) -> (MachinesConfig, Copies) {
        let mut config = Settings::of(settings).unplaced(None).expect("settings");
        let limits = Limits::open(kind.clone());
        let (copies, _) = apply(&mut config, record, &limits).expect("applied");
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

        // Nothing for one machine is nothing of these either, but for what the same command names.
        let mut nothing = Record {
            ways: [(ALL.to_owned(), Vec::new())].into(),
            ..Record::default()
        };
        for text in [ways, "github = \"host\"\nclaude = \"subscription\""] {
            nothing.claude = None;
            let (config, _) = settled(text, &nothing, &PRIVATE);
            assert_eq!(config.github, Some(GithubSignIn::None), "{text}");
            assert_eq!(config.claude, Some(ClaudeSignIn::None), "{text}");
            nothing.claude = Some(ClaudeSignIn::Broker);
            let (config, _) = settled("claude = \"subscription\"", &nothing, &PRIVATE);
            assert_eq!(
                config.claude,
                Some(ClaudeSignIn::Subscription),
                "the flag is over it"
            );
        }

        // What was chosen for one machine goes over all of it.
        let alone = Record {
            ways: [("github".to_owned(), Vec::new())].into(),
            ..Record::default()
        };
        let (config, _) = settled(ways, &alone, &PRIVATE);
        assert_eq!(config.github, Some(GithubSignIn::None));
    }
}
