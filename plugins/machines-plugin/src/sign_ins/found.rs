//! What the enabled plugins have sign-ins for, and which of them this computer has.
use super::shared::{self, Shared};
use crate::{
    cli::{printable, printable_lines},
    providers::{DESCRIBE_LIMIT, Host, Provider, call},
};
use bcode_machine_models::{
    agent::{
        AgentProgram, FoundSignIn, PackRequest, PackedSettings, PackedSignIn, SettingsRequest,
        SignInState, client as api,
    },
    agent_check::client as check_api,
    agent_share::{SignInShare, client as share_api},
    agent_use::client as use_api,
};
use futures_util::future::{join, join_all};
use std::{collections::BTreeSet, time::Duration};

/// The longest name of a sign-in. It is part of paths on machines.
const LONGEST: usize = 64;

/// How long a plugin may take to write what a machine gets. It may ask a service for it.
const PACK_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });

fn late() -> String {
    format!(
        "its plugin did not finish within {} seconds",
        PACK_LIMIT.as_secs()
    )
}

/// One sign-in, with the plugin that owns it.
#[derive(Clone, Debug)]
pub struct Found {
    plugin: String,
    pub told: FoundSignIn,
    /// Whether this computer keeps it for machines, though it was made on one.
    pub shared: Shared,
}

/// The same of an agent's program.
#[derive(Clone, Debug)]
pub struct Program {
    plugin: String,
    pub told: AgentProgram,
}

/// Everything that plugins told.
#[derive(Clone, Debug, Default)]
pub struct All {
    pub sign_ins: Vec<Found>,
    pub programs: Vec<Program>,
    /// Why something may be missing.
    pub problems: Vec<String>,
}

/// Whether this can be part of a path and of a shell command without a quote.
pub fn is_name(name: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
    !name.is_empty() && name.len() <= LONGEST && !name.starts_with('-') && name.bytes().all(plain)
}

/// Texts of a plugin as they may be shown in a terminal.
fn shown(mut told: FoundSignIn) -> FoundSignIn {
    let clean = |text: Option<String>| text.as_deref().map(printable);
    told.title = printable(&told.title);
    told.reason = clean(told.reason);
    told.account = clean(told.account);
    told.sign_in = clean(told.sign_in);
    told.sign_in_there = clean(told.sign_in_there);
    for way in &mut told.ways {
        way.risk = clean(way.risk.take());
        way.missing = clean(way.missing.take());
        way.fix = clean(way.fix.take());
    }
    told
}

/// Ask every plugin at once. One that fails or is slow hides none of the others.
pub async fn ask(host: &dyn Host, plugins: &[String]) -> All {
    let answers = join_all(plugins.iter().map(|plugin| async move {
        let both = join(
            call::<api::DescribeEndpoint>(host, plugin, &()),
            call::<api::FindEndpoint>(host, plugin, &()),
        );
        (plugin, tokio::time::timeout(DESCRIBE_LIMIT, both).await)
    }))
    .await;
    let mut all = All::default();
    let mut names = BTreeSet::new();
    let mut harnesses = BTreeSet::new();
    for (plugin, answer) in answers {
        let Ok((described, found)) = answer else {
            all.problems.push(format!("{plugin} did not answer"));
            continue;
        };
        let mut problem = |message: &str| {
            all.problems
                .push(format!("{plugin}: {}", printable_lines(message)));
        };
        match described {
            Ok(described) => {
                for told in described.programs {
                    if harnesses.insert(told.harness.clone()) {
                        let plugin = plugin.clone();
                        all.programs.push(Program { plugin, told });
                    }
                }
            }
            Err(error) => problem(&error.message),
        }
        match found {
            Ok(found) => {
                for told in found.sign_ins {
                    if !is_name(&told.name) {
                        problem("it has a sign-in whose name cannot be used");
                    } else if names.insert(told.name.clone()) {
                        let mut told = shown(told);
                        let shared = shared::apply(plugin, &mut told).unwrap_or_else(|error| {
                            problem(&error);
                            // Nothing is taken off machines for that.
                            told.state = SignInState::Unknown;
                            Shared::Never
                        });
                        all.sign_ins.push(Found {
                            plugin: plugin.clone(),
                            told,
                            shared,
                        });
                    } else {
                        problem(&format!("another plugin has the sign-in {}", told.name));
                    }
                }
            }
            Err(error) => problem(&error.message),
        }
    }
    all
}

impl All {
    /// The program that a harness runs.
    pub fn program(&self, harness: &str) -> Option<&Program> {
        let mut programs = self.programs.iter();
        programs.find(|program| program.told.harness == harness)
    }

    /// The sign-in of this name.
    pub fn sign_in(&self, name: &str) -> Option<&Found> {
        self.sign_ins.iter().find(|found| found.told.name == name)
    }

    /// The sign-in that is made on a machine itself, by its own name or by the harness that uses it.
    ///
    /// # Errors
    /// When there is none, with those that there are.
    pub fn made_there(&self, which: &str) -> Result<&Found, String> {
        let made = || (self.sign_ins.iter()).filter(|found| found.told.sign_in_there.is_some());
        let by_name = made().find(|found| found.told.name == which);
        let by_agent = || made().find(|found| found.told.harnesses.iter().any(|one| one == which));
        by_name.or_else(by_agent).ok_or_else(|| {
            let names: Vec<_> = made().map(|found| &*found.told.name).collect();
            let mut text = format!(
                "nothing is signed in to on a machine itself as {}. There are: {}. `bcode accounts` \
                 shows how machines get the others",
                printable(which),
                names.join(", ")
            );
            for problem in &self.problems {
                text.push('\n');
                text.push_str(problem);
            }
            text
        })
    }
}

impl Program {
    /// Have the plugin write the settings that machines may have.
    ///
    /// # Errors
    /// When it cannot, or takes too long.
    pub async fn settings(
        &self,
        host: &dyn Host,
        directory: String,
    ) -> Result<PackedSettings, String> {
        let request = SettingsRequest {
            harness: self.told.harness.clone(),
            directory,
        };
        let request = api::SettingsRequest { request };
        let packed = call::<api::SettingsEndpoint>(host, &self.plugin, &request);
        let packed = tokio::time::timeout(PACK_LIMIT, packed).await;
        packed
            .map_err(|_| late())?
            .map_err(|error| printable_lines(&error.message))
    }
}

impl Found {
    /// The command that tells on a machine whether somebody is signed in there, if its plugin has one.
    ///
    /// # Errors
    /// When the plugin does not say.
    pub async fn check(&self, provider: &Provider<'_>) -> Result<Option<String>, String> {
        let plugin = &self.plugin;
        if !provider.has_checks(plugin) {
            return Ok(None);
        }
        let host = provider.sign_ins().0;
        let told = call::<check_api::ChecksEndpoint>(host, plugin, &());
        let told = tokio::time::timeout(DESCRIBE_LIMIT, told).await;
        let told = told
            .map_err(|_| format!("{plugin} did not answer"))?
            .map_err(|error| format!("{plugin}: {}", printable_lines(&error.message)))?;
        let mut each = told
            .checks
            .into_iter()
            .filter(|one| one.name == self.told.name);
        let own = each.next();
        if each.next().is_some() {
            return Err(format!("{plugin}: multiple checks for {}", self.told.name));
        }
        Ok(own.map(|one| one.check))
    }

    /// The plugin that owns it.
    pub fn plugin(&self) -> &str {
        &self.plugin
    }

    /// Whether this computer has one that it can copy.
    pub fn can_be_copied(&self) -> bool {
        self.shared == Shared::Kept || self.told.state == SignInState::SignedIn
    }

    /// Where a machine has it, if the user's other machines can use it too.
    ///
    /// # Errors
    /// When the plugin does not say.
    pub async fn share(&self, provider: &Provider<'_>) -> Result<Option<SignInShare>, String> {
        let plugin = &self.plugin;
        if !provider.has_shares(plugin) {
            return Ok(None);
        }
        let host = provider.sign_ins().0;
        let told = call::<share_api::SharesEndpoint>(host, plugin, &());
        let told = tokio::time::timeout(DESCRIBE_LIMIT, told).await;
        let told = told
            .map_err(|_| format!("{plugin} did not answer"))?
            .map_err(|error| format!("{plugin}: {}", printable_lines(&error.message)))?;
        let mut each = told.shares.into_iter();
        let own = each.find(|one| one.name == self.told.name);
        Ok(own.map(|one| SignInShare {
            risk: printable(&one.risk),
            ..one
        }))
    }

    /// The script that tells on a machine whether the file of [`Self::share`] is what the agent uses, if
    /// it can use another one.
    ///
    /// # Errors
    /// When the plugin does not say.
    pub async fn in_file(&self, provider: &Provider<'_>) -> Result<Option<String>, String> {
        let plugin = &self.plugin;
        if !provider.has_uses(plugin) {
            return Ok(None);
        }
        let host = provider.sign_ins().0;
        let told = call::<use_api::UsesEndpoint>(host, plugin, &());
        let told = tokio::time::timeout(DESCRIBE_LIMIT, told).await;
        let told = told
            .map_err(|_| format!("{plugin} did not answer"))?
            .map_err(|error| format!("{plugin}: {}", printable_lines(&error.message)))?;
        let mut each = told.uses.into_iter();
        let own = each.find(|one| one.name == self.told.name);
        Ok(own.map(|one| one.in_file))
    }

    /// Have the plugin write what a machine needs.
    ///
    /// # Errors
    /// When it cannot, or takes too long.
    pub async fn pack(
        &self,
        host: &dyn Host,
        request: PackRequest,
    ) -> Result<PackedSignIn, String> {
        let request = api::PackRequest { request };
        let packed = call::<api::PackEndpoint>(host, &self.plugin, &request);
        let packed = tokio::time::timeout(PACK_LIMIT, packed).await;
        let packed = packed.map_or_else(
            |_| Err(late()),
            |packed| packed.map_err(|error| printable_lines(&error.message)),
        );
        packed.map_err(|error| format!("{}: {error}", self.told.title))
    }
}
