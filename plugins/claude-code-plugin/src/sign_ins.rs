//! Operator-only native launch choices. Never read account names or environment
//! variable references from a task, repository, or native observation.

use crate::config::{ApiBilling, InstanceConfig};
use bcode_claude_code::{BillingRoute, LaunchOptions, NativeEnvironment, SettingsInheritance};
use bcode_harness_models::{
    HarnessFailure, HarnessInstance, HarnessObservationKind, HarnessUsageLimit,
};
use bcode_model_provider_runtime::sign_ins::{SignIn, SignInPlan, Switching};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    instance: String,
    executable: String,
    config_namespace: String,
    profile: String,
    plan: SignInPlan,
}

fn bound_plan(raw: &str, instance: &HarnessInstance) -> Result<Option<SignInPlan>, HarnessFailure> {
    let bindings: Vec<Binding> = serde_json::from_str(raw).map_err(|_| HarnessFailure::Policy)?;
    let mut matching = bindings
        .into_iter()
        .filter(|item| item.instance == instance.instance_id);
    let Some(binding) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some()
        || binding.executable != instance.executable
        || binding.config_namespace != instance.config_namespace
        || binding.profile != instance.auth.profile
    {
        return Err(HarnessFailure::Policy);
    }
    Ok(Some(binding.plan))
}

#[derive(Default)]
struct Health {
    until: BTreeMap<SignIn, u64>,
    // Missing pins (including after restart) never authorize a change on resume.
    pins: BTreeMap<(String, String), SignIn>,
}

/// Machine-local cooldowns and session choices shared by the plugin runtime.
#[derive(Default)]
pub struct Accounts(Arc<Mutex<Health>>);

/// The non-secret choice retained by one native process.
pub struct Selection {
    accounts: Arc<Mutex<Health>>,
    account: SignIn,
    reason: &'static str,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Selection {
    pub(super) fn notice(&self) -> HarnessObservationKind {
        let billing = if self.account.paid() {
            "paid API credit"
        } else {
            "subscription"
        };
        HarnessObservationKind::Diagnostic {
            code: "claude_sign_in".into(),
            message: format!(
                "Claude Code selected {} ({billing}) — {}.",
                self.account.name(),
                self.reason
            ),
        }
    }

    pub(super) fn limited(&self, limit: &HarnessUsageLimit) {
        self.record(now(), limit);
    }

    fn record(&self, at: u64, limit: &HarnessUsageLimit) {
        let reset = limit
            .resets_at_ms
            .map(|ms| ms.div_ceil(1000))
            .filter(|reset| *reset > at && *reset - at <= 35 * 86_400)
            .unwrap_or_else(|| at.saturating_add(300));
        if let Ok(mut health) = self.accounts.lock() {
            let until = health.until.entry(self.account.clone()).or_default();
            *until = (*until).max(reset);
        }
    }
}

impl Accounts {
    pub(super) fn launch(
        &self,
        selected: &InstanceConfig,
        instance: &HarnessInstance,
        session: &str,
        options: &mut LaunchOptions,
    ) -> Result<Option<Selection>, HarnessFailure> {
        if !matches!(selected.billing, ApiBilling::Native { environment: true }) {
            return Ok(None);
        }
        let Some(raw) = std::env::var_os("BCODE_CLAUDE_SIGN_INS") else {
            return Ok(None);
        };
        let raw = raw
            .to_str()
            .filter(|raw| raw.len() <= 65_536)
            .ok_or(HarnessFailure::Policy)?;
        let Some(plan) = bound_plan(raw, instance)? else {
            return Ok(None);
        };
        self.select(
            &plan,
            (&instance.instance_id, session),
            options,
            now(),
            |key| std::env::var(key).ok(),
        )
        .map(Some)
    }

    fn select(
        &self,
        plan: &SignInPlan,
        (instance, session): (&str, &str),
        options: &mut LaunchOptions,
        at: u64,
        read: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Selection, HarnessFailure> {
        let mut names = BTreeSet::new();
        if plan.accounts.is_empty()
            || plan.accounts.len() > 32
            || plan.accounts.iter().any(|account| {
                let name = account.name();
                name.is_empty()
                    || name.len() > 48
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                    || !names.insert(name)
            })
        {
            return Err(HarnessFailure::Policy);
        }
        let mut health = self.0.lock().map_err(|_| HarnessFailure::Unavailable)?;
        let key = (instance.to_owned(), session.to_owned());
        let pinned = plan.switching == Switching::NewSessions;
        let resume = options.resume_session_id.is_some();
        let account = if resume && pinned {
            let previous = health.pins.get(&key).ok_or(HarnessFailure::Policy)?;
            plan.accounts
                .iter()
                .find(|item| *item == previous && !(item.paid() && plan.disable_api_credit))
        } else {
            plan.choose(!resume, |item| {
                health.until.get(item).is_some_and(|reset| {
                    reset.saturating_add(u64::from(plan.return_delay_seconds)) > at
                })
            })
        }
        .ok_or(HarnessFailure::Authentication)?;
        let (source, destination) = match account {
            SignIn::Subscription(_) => ("SUBSCRIPTION", "CLAUDE_CODE_OAUTH_TOKEN"),
            SignIn::ApiCredit(_) => ("API_CREDIT", "ANTHROPIC_API_KEY"),
        };
        let secret = read(&format!("BCODE_CLAUDE_{source}_{}", account.name()))
            .filter(|value| !value.is_empty() && !value.contains(char::is_whitespace))
            .ok_or(HarnessFailure::Authentication)?;
        if pinned && !resume {
            if health.pins.len() >= 4096 {
                health.pins.pop_first();
            }
            health.pins.insert(key, account.clone());
        }
        drop(health);
        // Inherited settings can supply a higher-priority key or change its destination.
        options.settings = SettingsInheritance::ExplicitSources;
        options.setting_sources.clear();
        options.environment = NativeEnvironment(crate::environment::launch(false));
        options.environment.0.insert(destination.into(), secret);
        options.billing_route = if account.paid() {
            BillingRoute::ApiKey
        } else {
            BillingRoute::SubscriptionToken
        };
        Ok(Selection {
            accounts: Arc::clone(&self.0),
            account: account.clone(),
            reason: if pinned && resume {
                "kept for this session"
            } else if account == &plan.accounts[0] {
                "first choice"
            } else {
                "earlier choices limited or disabled"
            },
        })
    }
}

#[cfg(test)]
#[path = "sign_in_tests.rs"]
mod tests;
