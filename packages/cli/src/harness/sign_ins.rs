//! `bcode harness sign-ins`: which sign-in the agents of a harness use, and what follows when one is
//! at its limit.
use crate::CliError;
use bcode_client::BcodeClient;
use bcode_config::harness::{
    HarnessAtLimit, HarnessSignInsConfig, HarnessSwitchBack, HarnessSwitchSessions,
};
use bcode_harness_models::{HarnessInstance, sign_ins_contract};
use bcode_plugin_sdk::managed_session as managed;
use bcode_session_models::SessionId;
use clap::{Args, ValueEnum};

/// The command that turns off that sessions go on with another sign-in.
pub const TURN_OFF: &str = "bcode harness sign-ins --at-limit wait";
/// Takes back the choice of a sign-in.
const AUTO: &str = "auto";

/// What a session does at the limit of its sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AtLimit {
    /// Go on with the next sign-in.
    Next,
    /// Wait for the reset, and say which other one you could go on with.
    Ask,
    /// Wait for the reset. Nothing is sent with another sign-in.
    Wait,
}

impl From<AtLimit> for HarnessAtLimit {
    fn from(at_limit: AtLimit) -> Self {
        match at_limit {
            AtLimit::Next => Self::Next,
            AtLimit::Ask => Self::Ask,
            AtLimit::Wait => Self::Wait,
        }
    }
}

/// Which sessions go on with another sign-in.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Sessions {
    /// Also those that run.
    All,
    /// Only new ones. Those that run keep what they began with.
    New,
}

/// When a session goes back to an earlier sign-in.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Back {
    /// After the reset of its limit.
    Reset,
    /// Not before that of the other one is reached.
    Never,
}

/// What to show and to change.
#[derive(Debug, Args)]
#[allow(clippy::struct_excessive_bools)] // One for each flag.
pub struct SignInsOptions {
    /// The agent, such as "claude-code". Not needed while only one can change its sign-in.
    harness: Option<String>,
    /// Only for this session. For everything on this computer without it.
    #[arg(long, value_name = "SESSION")]
    session: Option<SessionId>,
    /// Use this one first: its name, "subscription" or "api-credit". "auto" follows the order again.
    #[arg(long = "use", value_name = "NAME")]
    first: Option<String>,
    /// What a session does at the limit of its sign-in.
    #[arg(long, value_enum)]
    at_limit: Option<AtLimit>,
    /// The order in which they are used. Those that you leave out follow.
    #[arg(long, value_name = "NAME,NAME", value_delimiter = ',')]
    order: Vec<String>,
    /// Never use this one.
    #[arg(long, value_name = "NAME")]
    off: Vec<String>,
    /// Use this one again after `--off`.
    #[arg(long, value_name = "NAME")]
    on: Vec<String>,
    /// Which sessions go on with another sign-in.
    #[arg(long, value_enum)]
    sessions: Option<Sessions>,
    /// When a session goes back to an earlier sign-in.
    #[arg(long, value_enum)]
    back: Option<Back>,
    /// What each sign-in that costs may use in a day, in US dollars, by the estimate of the agent.
    #[arg(long, value_name = "USD")]
    per_day: Option<u32>,
    /// As --per-day, in a calendar month.
    #[arg(long, value_name = "USD")]
    per_month: Option<u32>,
    /// Try this one again although it was at a limit, as after you paid for it.
    #[arg(long, value_name = "NAME")]
    retry: Option<String>,
    /// First forget all that was set here before.
    #[arg(long)]
    reset: bool,
    /// Print the answer as JSON.
    #[arg(long)]
    json: bool,
}

impl SignInsOptions {
    const fn changes(&self) -> bool {
        self.reset
            || self.first.is_some()
            || self.at_limit.is_some()
            || !self.order.is_empty()
            || !self.off.is_empty()
            || !self.on.is_empty()
            || self.sessions.is_some()
            || self.back.is_some()
            || self.per_day.is_some()
            || self.per_month.is_some()
    }

    /// What is set anew, where `before` was set on this level.
    fn over(&self, before: HarnessSignInsConfig) -> HarnessSignInsConfig {
        let mut settings = if self.reset {
            HarnessSignInsConfig::default()
        } else {
            before
        };
        if let Some(first) = &self.first {
            settings.first = (first != AUTO).then(|| first.clone());
        }
        if let Some(at_limit) = self.at_limit {
            settings.at_limit = Some(at_limit.into());
        }
        if !self.order.is_empty() {
            settings.order = Some(self.order.clone());
        }
        if !self.off.is_empty() || !self.on.is_empty() {
            let (mut off, mut on) = (
                settings.off.unwrap_or_default(),
                settings.on.unwrap_or_default(),
            );
            on.extend(self.on.iter().cloned());
            on.retain(|name| !self.off.contains(name));
            off.extend(self.off.iter().cloned());
            off.retain(|name| !on.contains(name));
            settings.first = settings.first.filter(|first| !off.contains(first));
            settings.off = Some(off).filter(|off| !off.is_empty());
            settings.on = Some(on).filter(|on| !on.is_empty());
        }
        if let Some(sessions) = self.sessions {
            settings.sessions = Some(match sessions {
                Sessions::All => HarnessSwitchSessions::All,
                Sessions::New => HarnessSwitchSessions::New,
            });
        }
        if let Some(back) = self.back {
            settings.back = Some(match back {
                Back::Reset => HarnessSwitchBack::Reset,
                Back::Never => HarnessSwitchBack::Never,
            });
        }
        settings.per_day_usd = self.per_day.or(settings.per_day_usd);
        settings.per_month_usd = self.per_month.or(settings.per_month_usd);
        settings
    }
}

/// The only harness that can change its sign-in.
async fn only_harness(client: &BcodeClient) -> Result<String, CliError> {
    let mut harnesses = (client.plugin_services().await?.into_iter())
        .filter(|service| service.interface_id == sign_ins_contract::INTERFACE_ID_STR)
        .map(|service| service.plugin_id)
        .collect::<Vec<_>>();
    match (harnesses.pop(), harnesses.is_empty()) {
        (Some(only), true) => Ok(only),
        (None, _) => Err(CliError::InvalidArguments(
            "no agent here can change its sign-in".to_owned(),
        )),
        (Some(last), false) => {
            harnesses.push(last);
            Err(CliError::InvalidArguments(format!(
                "say which agent you mean: {}",
                harnesses.join(", ")
            )))
        }
    }
}

/// What Bcode does with the new sign-in `name`, where the harness of `provider_id` can go on with
/// another one.
pub fn use_of_new(
    host: &bcode_plugin::PluginHost,
    provider_id: &str,
    name: &str,
) -> Option<String> {
    let provider = crate::registered_auth_provider(host, provider_id).ok()?;
    let is_one_of_several =
        host.has_service(&provider.plugin_id, sign_ins_contract::INTERFACE_ID_STR);
    is_one_of_several.then(|| {
        format!(
            "Sessions go on with \"{name}\" when the sign-ins before it are at their limit. \
             `{TURN_OFF}` turns that off, and `bcode harness sign-ins` shows all of them."
        )
    })
}

fn settings_of(value: serde_json::Value) -> Result<HarnessSignInsConfig, CliError> {
    if value.is_null() {
        return Ok(HarnessSignInsConfig::default());
    }
    Ok(serde_json::from_value(value)?)
}

/// Show the sign-ins, after what `options` change.
pub(super) async fn execute(options: SignInsOptions) -> Result<(), CliError> {
    crate::ensure_server_running().await?;
    if let Some(session) = options.session {
        crate::unattended::go_to_session(session).await?;
    }
    let client = crate::daemon_start::client();
    let instance = match (&options.harness, options.session) {
        (None, Some(_)) => None,
        (Some(name), _) => Some(bcode_tui::harness_instance(name).await?),
        (None, None) => Some(bcode_tui::harness_instance(&only_harness(&client).await?).await?),
    };
    let request = |settings, retry| managed::ManagedSignInsRequest {
        instance: instance.clone(),
        session_id: options.session.map(Into::into),
        settings,
        retry,
    };
    let mut shown = client.managed_sign_ins(request(None, None)).await?;
    if options.changes() || options.retry.is_some() {
        let settings = if options.changes() {
            let settings = options.over(settings_of(shown.settings.clone())?);
            Some(serde_json::to_value(settings)?)
        } else {
            None
        };
        shown = client
            .managed_sign_ins(request(settings, options.retry.clone()))
            .await?;
    }
    if options.json {
        println!("{}", serde_json::to_string(&shown)?);
    } else {
        print!("{}", words(&shown, options.session)?);
    }
    Ok(())
}

/// Set for a session that is about to begin which sign-in it uses and what it does at a limit.
pub async fn set_for_new_session(
    session: SessionId,
    instance: &HarnessInstance,
    first: Option<&str>,
    at_limit: Option<AtLimit>,
) -> Result<(), CliError> {
    let settings = HarnessSignInsConfig {
        first: first.map(ToOwned::to_owned),
        at_limit: at_limit.map(Into::into),
        ..HarnessSignInsConfig::default()
    };
    crate::daemon_start::client()
        .managed_sign_ins(managed::ManagedSignInsRequest {
            instance: Some(instance.clone()),
            session_id: Some(session.into()),
            settings: Some(serde_json::to_value(settings)?),
            retry: None,
        })
        .await?;
    Ok(())
}

fn dollars(micros: u64) -> String {
    format!("${}.{:02}", micros / 1_000_000, micros % 1_000_000 / 10_000)
}

fn used(used: &managed::ManagedSignInUse) -> String {
    format!("{} ({}), because {}", used.name, used.title, used.reason)
}

/// The sign-ins as somebody reads them.
fn words(shown: &managed::ManagedSignIns, session: Option<SessionId>) -> Result<String, CliError> {
    if shown.sign_ins.is_empty() {
        return Ok(
            "This agent cannot change its sign-in, or a plan that is set for it alone decides.\n"
                .to_owned(),
        );
    }
    let mut text = String::new();
    let mut line = |line: String| {
        text.push_str(&line);
        text.push('\n');
    };
    line("In the order in which they are used:".to_owned());
    for item in &shown.sign_ins {
        let mut says = Vec::new();
        if item.costs {
            says.push(format!(
                "costs money or credit, about {} today and {} this month",
                dollars(item.day_cost_micros),
                dollars(item.month_cost_micros)
            ));
        }
        if item.is_off {
            says.push("turned off".to_owned());
        }
        if let Some(blocked) = &item.blocked {
            let until = item.blocked_until_ms.map_or_else(String::new, |until| {
                format!(", tried again at {}", crate::unattended::local_time(until))
            });
            says.push(format!("{blocked}{until}"));
        }
        let says = if says.is_empty() {
            String::new()
        } else {
            format!(": {}", says.join("; "))
        };
        line(format!("  {}  {}{says}", item.name, item.title));
    }
    if let Some(in_use) = &shown.in_use {
        line(format!("In use: {}", used(in_use)));
    }
    let next = shown
        .next
        .as_ref()
        .map_or_else(|| "nothing, as none may be used".to_owned(), used);
    line(format!(
        "{}: {next}",
        if session.is_some() {
            "Next turn"
        } else {
            "New sessions"
        }
    ));
    let effective = settings_of(shown.effective.clone())?;
    line(match effective.at_limit.unwrap_or_default() {
        HarnessAtLimit::Next if shown.sign_ins.len() > 1 => {
            format!("At a limit: go on with the next one. `{TURN_OFF}` turns that off.")
        }
        HarnessAtLimit::Next => {
            "At a limit: wait for the reset, as there is no other sign-in.".to_owned()
        }
        HarnessAtLimit::Ask => {
            "At a limit: wait, and say which other one is free. With `--session ID --at-limit next` that \
             session goes on with it."
                .to_owned()
        }
        HarnessAtLimit::Wait => "At a limit: wait for the reset.".to_owned(),
    });
    Ok(text)
}

#[cfg(test)]
#[path = "sign_ins_tests.rs"]
mod tests;
